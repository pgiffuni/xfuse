/*
 * BSD 2-Clause License
 *
 * Copyright (c) 2021, Khaled Emara
 * All rights reserved.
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
#![allow(clippy::unnecessary_cast)]

use std::{
    collections::HashMap,
    ffi::OsStr,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
        OnceLock,
        RwLock,
    },
    time::Duration,
};

use fuser::{
    BsdFileFlags,
    Errno,
    FileHandle,
    Filesystem,
    FopenFlags,
    Generation,
    INodeNo,
    InitFlags,
    KernelConfig,
    LockOwner,
    OpenFlags,
    Owner,
    RenameFlags,
    ReplyAttr,
    ReplyBmap,
    ReplyCreate,
    ReplyDirectory,
    ReplyEmpty,
    ReplyEntry,
    ReplyLseek,
    ReplyOpen,
    ReplyStatfs,
    ReplyWrite,
    ReplyXattr,
    Request,
    WriteFlags,
};
use libc::{ERANGE, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK};
// fallocate(2) mode flags (from linux/falloc.h)
const FALLOC_FL_KEEP_SIZE: i32 = 0x01;
const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;
const FALLOC_FL_COLLAPSE_RANGE: i32 = 0x08;
const FALLOC_FL_ZERO_RANGE: i32 = 0x10;
const FALLOC_FL_INSERT_RANGE: i32 = 0x20;
const FALLOC_FL_UNSHARE_RANGE: i32 = 0x40;
const FALLOC_FL_WRITE_ZEROES: i32 = 0x80;
use tracing::{debug, warn};

use super::{
    attr::Attr,
    block_device::{Access, BlockDevice},
    block_reader::BlockReader,
    capabilities::FsCapabilities,
    definitions::{XfsFsblock, XfsIno, XFS_DINODE_MAGIC},
    dinode::Dinode,
    dinode_core::XfsDinodeFmt,
    dir3::{
        Dir3,
        XFS_DIR3_FT_BLKDEV,
        XFS_DIR3_FT_CHRDEV,
        XFS_DIR3_FT_DIR,
        XFS_DIR3_FT_FIFO,
        XFS_DIR3_FT_REG_FILE,
        XFS_DIR3_FT_SOCK,
        XFS_DIR3_FT_SYMLINK,
        XFS_DIR3_FT_UNKNOWN,
    },
    dir3_sf::{ShortformDirectory, SF_OFFSET_STEP},
    dir_store,
    error::{no_entry, FsError, FsResult},
    filemap::FileMap,
    inode::RawDinode,
    log::{XlogRecHeader, XLOG_HEADER_MAGIC_NUM},
    sb::Sb,
    transaction::{CommitMode, Transaction, TransactionContext},
};
use crate::libxfuse::{
    btree::{BmdrBlock, Btree, BtreeRoot},
    delayed_alloc::{DelayedAlloc, GlobalReservation},
};

/// We must store the Superblock in a global variable.  This is unfortunate, and limits us to only
/// opening one disk image at a time, but it's necessary in order to use information from the
/// superblock within a Decode::decode implementation.
pub(super) static SUPERBLOCK: OnceLock<Sb> = OnceLock::new();

/// The superblock of the image being read, if one has been opened.
///
/// Several structures here cannot be decoded without it, because their *shape*
/// depends on the file system's layout: whether a directory entry carries a type
/// follows `ftype`, whether an inode number is 64 bits follows `nrext64`, and how
/// far into an inode a fork starts follows the inode size.  A decoder that cannot
/// have it has to say so.
///
/// The alternative was `SUPERBLOCK.get().unwrap()` at nine places, which is what
/// this replaces.  It converts "nobody opened an image in this process" -- a
/// mistake by whoever is reading, not a fault in the image -- into a panic, inside
/// a program whose whole job is reading images other people wrote, and it did so
/// on the very first attempt to read a directory in a unit test.
///
/// `ENODEV` is the error: there is no device, because there is no image.  It is
/// not `EUCLEAN`, which would blame the file system for the caller having no
/// context for it.
pub(super) fn try_superblock() -> Option<&'static Sb> {
    SUPERBLOCK.get()
}

/// The decode-time answer to "there is no image in this process".
pub const NO_IMAGE: &str = "no image has been opened in this process";

#[derive(Debug)]
struct OpenInode {
    dinode:        Dinode,
    count:         u64,
    /// Delayed allocation state for this inode.
    delayed:       DelayedAlloc,
    /// Raw write data staged for delayed allocation, stored as (file offset, bytes).
    /// These are written through `write_blocks` at flush time.
    staged_writes: Vec<(u64, Vec<u8>)>,
    /// Blocks reserved for the staged writes, to be given back when they are
    /// written or dropped.
    reserved:      u64,
}

/// An open file, as FUSE sees it.
///
/// FUSE asks the file system to open a file and then refers to that open file
/// by the handle it returns.  The handle is what tells a write that it is being
/// asked to modify a file that was actually opened, rather than a file number
/// that the kernel made up.
///
/// The file's position is not here.  FUSE sends the offset of every read and
/// write, so the kernel holds the position, and a second copy of it could only
/// disagree with the first.
#[derive(Debug)]
struct OpenFile {
    ino:   u64,
    flags: i32,
}

/// A BSD `flock(2)` lock held on one inode by one open file description.
///
/// `flock` locks whole files and belong to the open file description
/// identified by `LockOwner`, so they are keyed by `(ino, lock_owner)` rather
/// than by the file handle (`fh`), which is recycled per `open()`.  A lock
/// covers `[0, u64::MAX]`; `F_RDLCK` (shared) permits any number of
/// holders, `F_WRLCK` (exclusive) forbids every other holder.
#[derive(Debug, Clone, Copy)]
struct FlockLock {
    typ: i32, // F_RDLCK or F_WRLCK (F_UNLCK never stored)
}

/// All mutable state of a mounted volume.
///
/// This is kept inside a `Mutex` so that `Volume` can implement
/// `Filesystem` with `&self` methods (required by fuser 0.17 and later).  Locking
/// `state` is protected by an `RwLock` so that read-only FUSE operations
/// (`getattr`, `read`, `readdir`, `readlink`, `bmap`, `getxattr`, `listxattr`)
/// can run concurrently via shared read locks, while mutating operations
/// (`lookup`, `open`, `create`, `write`, etc.) acquire exclusive write locks.
/// Read-only fields (`sb`, `writable`, `no_open`, `no_opendir`) are outside the
/// lock to avoid holding it when the value is not needed.
#[derive(Debug)]
struct State {
    device:          BlockReader,
    rt_device:       Option<Arc<BlockDevice>>,
    #[allow(dead_code)] // Used on FreeBSD with --journal-device
    log_device: Option<Arc<BlockDevice>>,
    sb:              Sb,
    open_files:      HashMap<u64, OpenInode>,
    /// Inodes with no name left that the kernel still references.  They are
    /// freed on the last `forget`, or at unmount.
    unlinked:        std::collections::HashSet<u64>,
    handles:         HashMap<u64, OpenFile>,
    /// BSD `flock(2)` locks, keyed by `(ino, lock_owner.0)`.  Kept separate from
    /// the POSIX record locks (`setlk`) because their semantics differ
    /// (whole file, owned by the open file description, released by the last
    /// descriptor of that description).  See `flock`.
    flock_locks:     HashMap<(u64, u64), FlockLock>,
    next_handle:     u64,
    tx:              TransactionContext,
    writable:        bool,
    /// Global reservation counter for delayed allocation.
    reserved_blocks: GlobalReservation,
}

/// All the state a mounted XFS image needs to answer FUSE requests.
#[derive(Debug)]
pub struct Volume {
    state:      RwLock<State>,
    no_open:    AtomicBool,
    no_opendir: AtomicBool,
}

/// Free the blocks named by the extent list in an inode's data fork.
/// Zero the bytes `[from, to)` of a file wherever they are stored.  Holes and
/// preallocated blocks read as zeroes already.
fn zero_range(
    tx: &mut Transaction<'_>,
    sb: &Sb,
    map: &FileMap,
    from: u64,
    to: u64,
) -> FsResult<()> {
    let bs = u64::from(sb.sb_blocksize);
    let zeroes = vec![0u8; bs as usize];
    if from >= to {
        return Ok(());
    }
    for m in map.mapped(from / bs, to.div_ceil(bs)) {
        if m.unwritten {
            continue;
        }
        for i in 0..m.count {
            let start = (m.startoff + i) * bs;
            let a = from.max(start);
            let b = to.min(start + bs);
            if a < b {
                let at = sb.fsb_to_offset(m.fsb + i) + (a - start);
                tx.write_data(at, &zeroes[..(b - a) as usize])?;
            }
        }
    }
    Ok(())
}

fn free_core_extents(tx: &mut Transaction<'_>, sb: &Sb, raw: &RawDinode) -> FsResult<()> {
    for rec in raw.core_extents().into_iter().flatten() {
        if rec.br_blockcount == 0 {
            continue;
        }
        let mask = (1u64 << sb.sb_agblklog) - 1;
        let run = crate::libxfuse::alloc::free_space::FreeRun {
            start: (rec.br_startblock & mask) as u32,
            len:   rec.br_blockcount as u32,
        };
        let agno = (rec.br_startblock >> sb.sb_agblklog) as u32;
        crate::libxfuse::alloc::allocator::free_in_group(tx, sb, agno, run)?;
    }
    Ok(())
}

impl Volume {
    const TTL_RO: Duration = Duration::from_secs(u64::MAX);
    /// How long the kernel may cache an attribute or a directory entry.
    ///
    /// A read-only mount can hand out entries that never expire, because
    /// nothing in it ever changes, and that is what it does.
    ///
    /// A read-write mount cannot cache at all.  A write updates the modification
    /// time of the file it wrote, and the kernel would go on reporting the old
    /// one out of its own cache.  The proper fix is to tell the kernel to throw
    /// the inode away when it changes, which needs a notifier that this
    /// version of the FUSE library does not hand to a file system, so the cache
    /// is simply switched off.  That costs one round trip per attribute, which
    /// is the right trade for a file system that is still experimental: being
    /// right is worth more here than being quick.
    const TTL_RW: Duration = Duration::ZERO;

    /// Open an image.
    ///
    /// `writable` asks for a read-write mount.  It is refused, rather than
    /// quietly downgraded, if the image has features that this implementation
    /// cannot keep up to date, because a read-write mount that silently ignores
    /// a feature corrupts the image.
    pub fn new(
        device_name: &Path,
        rt_device_name: Option<&PathBuf>,
        log_device_name: Option<&PathBuf>,
        writable: bool,
        journal: bool,
    ) -> FsResult<Volume> {
        let access = if writable {
            Access::ReadWrite
        } else {
            Access::ReadOnly
        };
        let block_device = Arc::new(BlockDevice::open(device_name, access)?);
        let mut device = BlockReader::from_device(Arc::clone(&block_device));
        let rt_device = rt_device_name
            .map(|n| BlockDevice::open(n, Access::ReadOnly).map(Arc::new))
            .transpose()?;

        let log_device = log_device_name
            .map(|n| BlockDevice::open(n, Access::ReadWrite).map(Arc::new))
            .transpose()?;

        let superblock = Sb::from(device.by_ref());
        let capabilities = FsCapabilities::inspect(&superblock, rt_device.is_some());
        if writable && !capabilities.writable() {
            return Err(FsError::read_only(capabilities.refusal()));
        }
        if superblock.is_read_only() {
            return Err(FsError::read_only(
                "the superblock says that this file system is read-only",
            ));
        }
        SUPERBLOCK.set(superblock).map_err(|_| FsError::Corrupt {
            what: "a second image was opened in the same process".into(),
        })?;

        if let Some(rtdev) = &rt_device {
            let rtdev_blocks = rtdev.size() / u64::from(superblock.sb_blocksize);
            if rtdev_blocks != superblock.sb_rblocks {
                warn!(
                    "realtime device size mismatch.  Expected {} blocks; found {}",
                    superblock.sb_rblocks, rtdev_blocks
                );
            }
        }

        if superblock.sb_rootino == 0 {
            return Err(FsError::Corrupt {
                what: "the superblock has no root inode".into(),
            });
        }

        // A read-write mount must never replay a log whose record format xfuse
        // does not understand.  The current log writer does not emit real XFS
        // records, so replaying would apply garbage to the image.  Refuse to
        // mount read-write while the log holds unapplied records (a log left
        // dirty by Linux or by an earlier, unsafe xfuse mount).
        if writable {
            Self::refuse_dirty_log(Arc::clone(&block_device), &superblock)?;
        }

        let mut root_inode = Dinode::from(device.by_ref(), &superblock, superblock.sb_rootino);
        if (root_inode.di_core.di_mode as u32) & (S_IFMT as u32) == (S_IFDIR as u32) {
            let _ = root_inode.get_dir(device.by_ref(), &superblock);
        }
        let mut open_files = HashMap::new();
        open_files.insert(
            1,
            OpenInode {
                dinode:        root_inode,
                count:         1,
                delayed:       DelayedAlloc::new(),
                staged_writes: Vec::new(),
                reserved:      0,
            },
        );

        debug!(
            "mounting {device_name:?}: {capabilities}, real-time device: {}, {} allocation \
             groups, {} bytes per block",
            capabilities.has_realtime(),
            superblock.agcount(),
            superblock.sb_blocksize
        );

        let mode = if journal {
            if superblock.version() == 5 {
                CommitMode::Journal
            } else {
                eprintln!(
                    "warning: journaling requested but this is a version {} file system; running \
                     without the journal",
                    superblock.version()
                );
                CommitMode::Direct
            }
        } else if writable {
            CommitMode::Direct
        } else {
            CommitMode::ReadOnly
        };
        let tx = TransactionContext::new(
            block_device,
            log_device.as_ref().map(Arc::clone),
            &superblock,
            mode,
        );

        Ok(Volume {
            state:      RwLock::new(State {
                device,
                rt_device,
                log_device,
                sb: superblock,
                open_files,
                unlinked: Default::default(),
                handles: HashMap::new(),
                flock_locks: HashMap::new(),
                next_handle: 1,
                tx,
                writable,
                reserved_blocks: GlobalReservation::new(),
            }),
            no_open:    AtomicBool::new(false),
            no_opendir: AtomicBool::new(false),
        })
    }

    /// Refuse a read-write mount when the log holds unapplied records.
    ///
    /// xfuse does not yet understand real XFS log records, so it cannot replay
    /// them.  A read-write mount on a dirty log would leave the image in an
    /// inconsistent state, so the mount is refused instead.
    ///
    /// The head is the block of the last current-cycle log record found in the
    /// region; the tail is the superblock's last-written sequence
    /// (`sb_lsn`, version 5).  When the head is beyond the tail, records have
    /// not been applied to the main file system and the log is dirty.
    fn refuse_dirty_log(device: Arc<BlockDevice>, sb: &Sb) -> FsResult<()> {
        let log_blocks = sb.log_blocks_len();
        if log_blocks == 0 {
            return Ok(()); // no log region, nothing to be dirty
        }
        // The dirty-log check only applies to version 5 file systems, whose
        // journal xfuse will one day write and replay.  Version 4 file systems
        // are mounted read-write without consulting the log.
        if !sb.has_crc() {
            return Ok(());
        }
        let bs = u64::from(sb.sb_blocksize);
        let start = sb.log_start_bytes();
        let len = (log_blocks * bs) as usize;
        let mut buf = vec![0u8; len];
        device.read_at(&mut buf, start)?;

        // The superblock's last-written sequence number: the checkpoint tail,
        // stored at offset 240 (`sb_lsn`) in the version 5 superblock.
        let mut current_cycle: u32 = 0;
        let mut tail_block: u64 = 0;
        let mut raw = [0u8; 8];
        if device.read_at(&mut raw, 240).is_ok() {
            let lsb = u64::from_be_bytes(raw);
            current_cycle = (lsb >> 32) as u32;
            tail_block = lsb & 0xFFFFFFFF;
        }

        let mut head_block: Option<u64> = None;
        for i in 0..log_blocks {
            let at = (i as usize) * bs as usize;
            if at + 48 > buf.len() {
                break;
            }
            if u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) != XLOG_HEADER_MAGIC_NUM {
                continue;
            }
            if let Ok(header) = XlogRecHeader::decode(&buf[at..]) {
                if current_cycle == 0 {
                    current_cycle = current_cycle.max(header.cycle);
                }
                if header.cycle == current_cycle {
                    let blk = header.lsn.block() as u64;
                    head_block = head_block.map(|m| m.max(blk)).or(Some(blk));
                }
            }
        }

        if let Some(head) = head_block {
            if head > tail_block {
                return Err(FsError::Corrupt {
                    what: "the log holds unapplied records; refusing read-write mount".into(),
                });
            }
        }
        Ok(())
    }

    /// Test-only accessor: delegates to `State::add_dirent`.
    #[allow(dead_code)]
    pub fn add_dirent(&self, parent: u64, name: &[u8], ino: u64, ftype: u8) -> FsResult<()> {
        self.state
            .write()
            .unwrap()
            .add_dirent(parent, name, ino, ftype)
    }

    /// Test-only accessor: delegates to `State::remove_dirent`.
    #[allow(dead_code)]
    pub fn remove_dirent(&self, parent: u64, name: &[u8]) -> FsResult<()> {
        self.state.write().unwrap().remove_dirent(parent, name)
    }
}

impl State {
    /// How long the kernel may cache things, given whether this mount can
    /// change them.
    fn ttl(&self) -> Duration {
        if self.writable {
            Volume::TTL_RW
        } else {
            Volume::TTL_RO
        }
    }

    /// The end of the data staged for `ino` but not yet written to the image.
    fn staged_end(&self, ino: u64) -> Option<u64> {
        let oi = self.open_files.get(&ino)?;
        oi.staged_writes
            .iter()
            .map(|(offset, data)| offset + data.len() as u64)
            .max()
    }

    /// The attributes to report for a cached inode.  Writes that are still
    /// staged have already succeeded as far as the caller knows, so they count
    /// towards the size.
    fn attr_of(&self, ino: u64) -> Result<fuser::FileAttr, i32> {
        let oi = self.open_files.get(&ino).ok_or(libc::ENOENT)?;
        let mut attr = oi.dinode.di_core.stat(ino)?;
        if let Some(end) = self.staged_end(ino) {
            attr.size = attr.size.max(end);
        }
        Ok(attr)
    }

    /// Answer with the attributes of an inode the kernel has already looked up,
    /// for the paths that have changed one and must say what it now is.
    fn reply_attr_of(&mut self, ino: u64, reply: ReplyAttr) {
        let ttl = self.ttl();
        match self.attr_of(ino) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    /// The image's inode number for a FUSE inode number.
    ///
    /// FUSE insists that the root directory be inode 1, and XFS does not agree,
    /// so one file has two names here.  Everything that goes to the image needs
    /// the XFS one.
    fn xfs_ino(&self, ino: u64) -> XfsIno {
        if ino == 1 {
            self.sb.sb_rootino
        } else {
            ino as XfsIno
        }
    }

    fn open_inode(&mut self, ino: u64) -> &mut OpenInode {
        let sb = &self.sb;
        let xfs_ino = if ino == 1 {
            sb.sb_rootino
        } else {
            ino as XfsIno
        };
        self.open_files
            .entry(ino)
            .and_modify(|e| e.count += 1)
            .or_insert_with(|| {
                self.device.set_bufsize(sb.inode_size());
                let mut dinode = Dinode::from(self.device.by_ref(), sb, xfs_ino);
                let mode = dinode.di_core.di_mode as u32;
                if mode & (S_IFMT as u32) == (S_IFDIR as u32) {
                    let _ = dinode.get_dir(self.device.by_ref(), sb);
                } else if mode & (S_IFMT as u32) == (S_IFREG as u32) {
                    let _ = dinode.get_file();
                }
                OpenInode {
                    dinode,
                    count: 1,
                    delayed: DelayedAlloc::new(),
                    staged_writes: Vec::new(),
                    reserved: 0,
                }
            })
    }

    /// Re-read an inode from disk after a transaction and restore its cached
    /// extent map / directory data fork, so that read-only FUSE operations (which
    /// use `read()` locks) can use the cached accessors.
    fn refresh_inode(&mut self, ino: u64) {
        let sb = &self.sb;
        let xfs_ino = self.xfs_ino(ino);
        self.device.invalidate();
        self.device.set_bufsize(sb.inode_size());
        let mut dinode = Dinode::from(self.device.by_ref(), sb, xfs_ino);
        let mode = dinode.di_core.di_mode as u32;
        if mode & (S_IFMT as u32) == (S_IFDIR as u32) {
            let _ = dinode.get_dir(self.device.by_ref(), sb);
        } else if mode & (S_IFMT as u32) == (S_IFREG as u32) {
            let _ = dinode.get_file();
        }
        if let Some(oi) = self.open_files.get_mut(&ino) {
            oi.dinode = dinode;
        }
    }

    /// Flush delayed allocation state for an inode.
    ///
    /// This is the C3 flush path: coalesce adjacent staged writes, allocate
    /// blocks for the coalesced ranges, write data, update the extent map, and
    /// commit — reusing the existing [`write_blocks`](Self::write_blocks)
    /// implementation for each coalesced write.
    ///
    /// Called from [`flush`](Filesystem::flush), [`fsync`](Filesystem::fsync),
    /// [`release`](Filesystem::release), and [`read`](Filesystem::read) when
    /// staged data overlaps the read range.
    fn flush_inode(&mut self, ino: u64) -> FsResult<()> {
        let has_staged = self
            .open_files
            .get(&ino)
            .map(|oi| !oi.staged_writes.is_empty())
            .unwrap_or(false);
        if !has_staged {
            return Ok(());
        }

        // Take the staged writes out of the inode so we can borrow `self`
        // mutably for write_blocks.
        let mut staged_writes: Vec<(u64, Vec<u8>)> = {
            let oi = self
                .open_files
                .get_mut(&ino)
                .ok_or_else(|| no_entry(b"an inode the kernel has not looked up"))?;
            std::mem::take(&mut oi.staged_writes)
        };

        // C3: Coalesce adjacent staged writes so that sequential writes
        // produce a single extent and a single transaction, reducing
        // fragmentation and transaction overhead.
        staged_writes.sort_unstable_by_key(|(offset, _)| *offset);
        let mut coalesced: Vec<(u64, Vec<u8>)> = Vec::with_capacity(staged_writes.len());
        for (offset, data) in staged_writes {
            if let Some(last) = coalesced.last_mut() {
                if last.0 + last.1.len() as u64 == offset {
                    last.1.extend_from_slice(&data);
                    continue;
                }
            }
            coalesced.push((offset, data));
        }

        // Process each coalesced write through the existing extending write path.
        // write_blocks reads the in-memory inode, allocates blocks, writes
        // data, updates extents, and commits — refreshing the inode cache on
        // success.
        let bs = u64::from(self.sb.sb_blocksize);
        let mut failed: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut needed = 0;
        let mut error = None;
        for (offset, data) in coalesced {
            let end = offset + data.len() as u64;
            if let Err(e) = self.write_blocks(ino, offset, &data) {
                warn!("inode {ino}: flushing staged write at {offset}..{end} failed: {e}");
                needed += end.div_ceil(bs) - offset / bs;
                failed.push((offset, data));
                error.get_or_insert(e);
            }
        }

        // The caller was told that these writes succeeded, so what could not be
        // written stays staged, with its share of the reservation, for a later
        // flush to try again.
        if let Some(oi) = self.open_files.get_mut(&ino) {
            let excess = oi.reserved.saturating_sub(needed);
            oi.reserved -= excess;
            self.reserved_blocks.release(excess);
            if failed.is_empty() {
                oi.delayed.take_dirty();
            }
            oi.staged_writes = failed;
        }

        error.map_or(Ok(()), Err)
    }

    /// Forget the staged data of `ino` from `size` on, for a file being cut to
    /// that length.
    fn discard_staged_from(&mut self, ino: u64, size: u64) {
        let Some(oi) = self.open_files.get_mut(&ino) else {
            return;
        };
        oi.staged_writes.retain_mut(|(offset, data)| {
            data.truncate(usize::try_from(size.saturating_sub(*offset)).unwrap_or(usize::MAX));
            !data.is_empty()
        });
        if oi.staged_writes.is_empty() {
            self.reserved_blocks
                .release(std::mem::take(&mut oi.reserved));
        }
    }

    /// Re-read a directory after it has been modified, so that later lookups
    /// see the new entries.  The inode must stay in `open_files`: the kernel
    /// still holds a reference to it, and only `forget` may drop it.
    fn invalidate_dir_cache(&mut self, fuse_ino: u64) {
        self.refresh_inode(fuse_ino);
    }

    /// Free an inode that has just lost its last name, or remember to do so at
    /// the last `release` if it is still open.
    ///
    /// This deliberately does not wait for `forget`: lookup counts differ
    /// between kernels, and an inode that is never forgotten would never be
    /// freed.  The cached copy stays for the kernel's remaining references.
    fn drop_unnamed(&mut self, ino: u64) {
        self.refresh_inode(ino);
        self.unlinked.insert(ino);
        self.reclaim_if_closed(ino);
    }

    fn reclaim_if_closed(&mut self, ino: u64) {
        if self.handles.values().any(|h| h.ino == ino) || !self.unlinked.remove(&ino) {
            return;
        }
        if let Some(oi) = self.open_files.get_mut(&ino) {
            oi.staged_writes.clear();
            self.reserved_blocks
                .release(std::mem::take(&mut oi.reserved));
        }
        if let Err(e) = self.reclaim(ino) {
            warn!("inode {ino}: freeing it failed: {e}");
        }
    }

    /// Return an unlinked inode and its blocks to the free space.
    fn reclaim(&mut self, ino: u64) -> FsResult<()> {
        let sb = self.sb;
        let xfs_ino = self.xfs_ino(ino);
        let at = sb.inode_offset(xfs_ino);
        let mut tx = self.begin();
        let bytes = tx.read_bytes(at, sb.inode_size())?;
        let mut raw = RawDinode::from_bytes(bytes)?;
        if matches!(raw.mode() & libc::S_IFMT as u16, t if t == libc::S_IFREG as u16) {
            FileMap::load(&mut tx, &raw, xfs_ino)?.free_all(&mut tx, &sb)?;
        } else {
            free_core_extents(&mut tx, &sb, &raw)?;
        }
        crate::libxfuse::alloc::allocator::free_ino(&mut tx, &sb, xfs_ino)?;
        raw.set_format(0);
        raw.set_size(0);
        raw.set_nblocks(0);
        raw.set_nlink(0);
        raw.set_mode(0);
        raw.set_uid(0);
        raw.set_gid(0);
        raw.set_next_unlinked();
        tx.write_bytes(at, raw.as_bytes())?;
        tx.commit()?;
        self.device.invalidate();
        Ok(())
    }

    /// Whether directory `dir` is `ancestor` or lies below it.
    fn is_within(&mut self, dir: XfsIno, ancestor: XfsIno) -> FsResult<bool> {
        let sb = self.sb;
        let mut cur = dir;
        // Bounded, so that a damaged image cannot loop forever.
        for _ in 0..4096 {
            if cur == ancestor {
                return Ok(true);
            }
            if cur == sb.sb_rootino {
                return Ok(false);
            }
            let at = sb.inode_offset(cur);
            let mut tx = self.begin();
            let parent = tx
                .read_bytes(at, sb.inode_size())
                .and_then(RawDinode::from_bytes)
                .and_then(|raw| dir_store::load(&mut tx, &sb, &raw));
            tx.abort();
            cur = parent?.parent;
        }
        Err(FsError::corrupt("directory parents form a loop"))
    }

    /// Change a regular file's blocks, data and size in one transaction.
    ///
    /// `change` gets the inode, its size and its block map.  The map is stored
    /// if it was modified, then the inode with new times.
    fn change_file<F>(&mut self, ino: u64, change: F) -> FsResult<()>
    where
        F: FnOnce(&mut Transaction<'_>, &Sb, &mut RawDinode, &mut FileMap, u32) -> FsResult<()>,
    {
        let sb = self.sb;
        let xfs_ino = self.xfs_ino(ino);
        let at = sb.inode_offset(xfs_ino);
        let mut tx = self.begin();
        let mut raw = RawDinode::from_bytes(tx.read_bytes(at, sb.inode_size())?)?;
        let mut map = FileMap::load(&mut tx, &raw, xfs_ino)?;
        change(
            &mut tx,
            &sb,
            &mut raw,
            &mut map,
            sb.locate_ino(xfs_ino).agno,
        )?;
        if map.is_modified() {
            map.store(&mut tx, &sb, &mut raw, xfs_ino)?;
        }
        let now = std::time::SystemTime::now();
        raw.set_mtime(now);
        raw.set_ctime(now);
        raw.finalise();
        tx.write_bytes(at, raw.as_bytes())?;
        tx.commit()?;
        // The cached inode is now behind the image.
        self.refresh_inode(ino);
        Ok(())
    }

    /// Write `data` at `offset`, allocating whatever the range lacks and
    /// growing the file if it ends past it.
    fn write_blocks(&mut self, ino: u64, offset: u64, data: &[u8]) -> FsResult<()> {
        let end = offset + data.len() as u64;
        self.change_file(ino, |tx, sb, raw, map, agno| {
            let bs = u64::from(sb.sb_blocksize);
            let size = u64::try_from(raw.size()).map_err(FsError::from)?;
            if end > size {
                // Whatever lay past the old end becomes part of the file.
                zero_range(tx, sb, map, size, offset)?;
                raw.set_size(end as i64);
            }
            let (first, last) = (offset / bs, end.div_ceil(bs));
            map.set_written(tx, sb, first, last)?;
            map.allocate(tx, sb, agno, first, last, false)?;
            for m in map.mapped(first, last) {
                let from = offset.max(m.startoff * bs);
                let to = end.min((m.startoff + m.count) * bs);
                let at = sb.fsb_to_offset(m.fsb) + (from - m.startoff * bs);
                tx.write_data(at, &data[(from - offset) as usize..(to - offset) as usize])?;
            }
            Ok(())
        })
    }

    /// Begin a transaction on the data device.
    fn begin(&mut self) -> Transaction<'_> {
        self.tx.begin()
    }

    /// Choose an allocation group for a new inode.  Use the same AG as the
    /// parent directory.  A real implementation would round-robin or pick the AG
    /// with the most free inodes.
    fn alloc_group_for_new_inode(&self, parent_ino: XfsIno) -> u32 {
        self.sb.locate_ino(parent_ino).agno
    }

    /// Allocate an inode within an existing chunk in the given group.
    fn allocate_inode_in_group(
        tx: &mut Transaction<'_>,
        sb: &Sb,
        agno: u32,
        mode: u16,
        uid: u32,
        gid: u32,
    ) -> FsResult<XfsIno> {
        use crate::libxfuse::alloc::allocator::allocate_ino;

        let new_xfs_ino = allocate_ino(tx, sb, agno, mode, uid, gid)?.ok_or(FsError::NoSpace)?;
        Ok(new_xfs_ino)
    }

    /// Convert XFS inode number to FUSE inode number (inverse of xfs_ino).
    #[allow(dead_code)]
    fn make_fuse_ino(&self, xfs_ino: XfsIno) -> u64 {
        if xfs_ino == self.sb.sb_rootino {
            1
        } else {
            xfs_ino
        }
    }

    /// Static version of make_fuse_ino that takes the superblock as a parameter.
    fn make_fuse_ino_static(xfs_ino: XfsIno, sb: &Sb) -> u64 {
        if xfs_ino == sb.sb_rootino {
            1
        } else {
            xfs_ino
        }
    }

    /// Add one entry to a **shortform** directory.
    ///
    /// The representation is mutated and re-serialised; persistence is the
    /// caller's transaction, which is the shape the rest of this file uses.
    ///
    /// It refuses rather than approximating in three cases, each of which would
    /// otherwise leave a directory `xfs_repair` accepts and that has lost something:
    ///
    /// * a directory that is **not** shortform.  Block, leaf and node directories are
    ///   a different format and are not implemented, which is `ENOSYS` -- not
    ///   `ENOSPC`, which would send the caller looking for space, and not `EINVAL`.
    /// * an **empty** directory, because the offset its first entry takes cannot be
    ///   derived: the base is 48 in one file system here and 96 in another and has
    ///   not been identified, and an empty directory is the one case that cannot show
    ///   it.  Inventing it would produce offsets nothing could explain.
    /// * data that does not fit, which `set_data_bytes` refuses for the same
    ///   reason: a shortform directory that outgrows its inode is a transition this
    ///   project has not built.
    #[allow(dead_code)] // Used as soon as create() and unlink() exist; only reachable then.
    fn add_dirent(
        &mut self,
        parent_ino: u64,
        name: &[u8],
        child_ino: u64,
        ftype: u8,
    ) -> FsResult<()> {
        use crate::libxfuse::dir3_sf::ShortformDirectory;
        let sb = self.sb;
        let inode_offset = sb.inode_offset(self.xfs_ino(parent_ino));
        let owner = self.xfs_ino(parent_ino);
        let mut tx = self.begin();
        let bytes = tx.read_bytes(inode_offset, sb.inode_size())?;
        let mut raw = RawDinode::from_bytes(bytes)?;
        let mut dir = dir_store::load(&mut tx, &sb, &raw)?;
        let first_offset = ShortformDirectory::first_entry_offset(&sb);
        dir.add(name, ftype, child_ino, first_offset)?;
        let now = std::time::SystemTime::now();
        raw.set_mtime(now);
        raw.set_ctime(now);
        dir_store::store(&mut tx, &sb, &mut raw, owner, &dir)?;
        tx.write_bytes(inode_offset, raw.as_bytes())?;
        tx.commit()?;
        self.device.invalidate();
        Ok(())
    }

    /// Remove one entry from a **shortform** directory.
    ///
    /// Every survivor is left byte for byte alone, because that is what the kernel
    /// does: removing the first and last entries of a four-entry directory moved the
    /// survivors from bytes 15 and 24 to 6 and 15 and left their stored offsets at
    /// 112 and 128.  A renumbering implementation would diverge from XFS on the
    /// first removal.
    #[allow(dead_code)] // Used as soon as create() and unlink() exist; only reachable then.
    fn remove_dirent(&mut self, parent_ino: u64, name: &[u8]) -> FsResult<()> {
        let sb = self.sb;
        let inode_offset = sb.inode_offset(self.xfs_ino(parent_ino));
        let owner = self.xfs_ino(parent_ino);
        let mut tx = self.begin();
        let bytes = tx.read_bytes(inode_offset, sb.inode_size())?;
        let mut raw = RawDinode::from_bytes(bytes)?;
        let mut dir = dir_store::load(&mut tx, &sb, &raw)?;
        dir.remove(name)?;
        let now = std::time::SystemTime::now();
        dir_store::store(&mut tx, &sb, &mut raw, owner, &dir)?;
        raw.set_mtime(now);
        raw.set_ctime(now);
        raw.finalise();
        tx.write_bytes(inode_offset, raw.as_bytes())?;
        tx.commit()?;
        self.device.invalidate();
        Ok(())
    }

    /// Shorten a file, giving the blocks it no longer covers back to the group
    /// they came from.
    ///
    /// Growing is a different operation and not this one: a file made longer is
    /// made longer by being written to, and a `truncate` that made it longer would
    /// be inventing zeroed blocks nobody asked for.  So a request for a size at
    /// or above the current one only moves the size, and the space between the old
    /// end and the new one reads as zeroes because there is nothing there.
    ///
    /// Which is also the whole of what a sparse file is, so growing this way is
    /// right rather than a shortcut: the blocks are not allocated and the extents
    /// are not extended.
    ///
    /// The blocks that are given back are the ones whose *whole* extent is above
    /// the new end, plus the tail of the extent that straddles it.  Which blocks
    /// those are is decided from the inode's own extents, not from anything the
    /// caller says, and the two spaces an extent names are converted carefully:
    /// a file names image blocks and the allocator names blocks within a group,
    /// and one used where the other belongs points at the right block in the
    /// wrong group.
    ///
    /// Every count moves in the same transaction: the extents, the size, the
    /// block count and the times, and the group's free space.  An inode that has
    /// lost its extents but not its block count is what `xfs_repair` reports as
    /// `bad nblocks`, and an inode that still lists an extent whose blocks have
    /// been handed to something else is a file that reads another file's data.
    fn truncate(&mut self, ino: u64, new_size: u64) -> FsResult<u32> {
        if !self.writable {
            return Err(FsError::read_only("truncate"));
        }
        // Flush any staged delayed-allocation writes before modifying metadata,
        // so the on-disk inode reflects all pending writes.
        self.flush_inode(ino)?;
        let format = self
            .open_files
            .get(&ino)
            .ok_or_else(|| no_entry(b"an inode the kernel has not looked up"))?
            .dinode
            .di_core
            .di_format;
        if !matches!(format, XfsDinodeFmt::Extents | XfsDinodeFmt::Btree) {
            return Err(FsError::invalid(
                libc::ENOTSUP,
                format!("truncating a file whose data fork is in format {format:?}"),
            ));
        }
        self.change_file(ino, |tx, sb, raw, map, _| {
            let bs = u64::from(sb.sb_blocksize);
            let size = u64::try_from(raw.size()).map_err(FsError::from)?;
            if new_size < size {
                map.remove(tx, sb, new_size.div_ceil(bs), u64::MAX)?;
                zero_range(tx, sb, map, new_size, new_size.div_ceil(bs) * bs)?;
            } else {
                // Longer: the new part is a hole, or zeroed blocks.
                zero_range(tx, sb, map, size, new_size)?;
            }
            raw.set_size(new_size as i64);
            Ok(())
        })?;
        Ok(0)
    }

    fn do_fallocate(&mut self, ino: u64, offset: u64, length: u64, mode: i32) -> FsResult<()> {
        let refuse = |errno, what: &str| Err(FsError::invalid(errno, what.to_string()));
        let keep_size = mode & FALLOC_FL_KEEP_SIZE != 0;
        let punch = mode & FALLOC_FL_PUNCH_HOLE != 0;
        let zero = mode & FALLOC_FL_ZERO_RANGE != 0;
        if mode
            & (FALLOC_FL_COLLAPSE_RANGE
                | FALLOC_FL_INSERT_RANGE
                | FALLOC_FL_UNSHARE_RANGE
                | FALLOC_FL_WRITE_ZEROES)
            != 0
        {
            return refuse(libc::ENOTSUP, "an unsupported fallocate mode");
        }
        if punch && (!keep_size || zero) {
            return refuse(
                libc::EINVAL,
                "punching a hole must keep the size and nothing else",
            );
        }
        let oi = self
            .open_files
            .get(&ino)
            .ok_or_else(|| no_entry(b"an inode the kernel has not looked up"))?;
        let format = oi.dinode.di_core.di_format;
        if !matches!(format, XfsDinodeFmt::Extents | XfsDinodeFmt::Btree) || oi.dinode.is_realtime()
        {
            return refuse(libc::ENOTSUP, "fallocate on this kind of file");
        }
        let end = offset
            .checked_add(length)
            .filter(|end| i64::try_from(*end).is_ok())
            .ok_or_else(|| FsError::invalid(libc::EFBIG, "the range is too large"))?;
        if length == 0 {
            return Ok(());
        }
        self.change_file(ino, |tx, sb, raw, map, agno| {
            let bs = u64::from(sb.sb_blocksize);
            let size = u64::try_from(raw.size()).map_err(FsError::from)?;
            if punch {
                // Whole blocks are freed, the partial ones at the edges zeroed.
                let first = offset.div_ceil(bs);
                let last = end / bs;
                if first < last {
                    map.remove(tx, sb, first, last)?;
                }
                return zero_range(tx, sb, map, offset, end);
            }
            if !keep_size && end > size {
                zero_range(tx, sb, map, size, end)?;
                raw.set_size(end as i64);
            }
            if zero {
                zero_range(tx, sb, map, offset, end)?;
            }
            map.allocate(tx, sb, agno, offset / bs, end.div_ceil(bs), true)
        })
    }

    fn write_data(&mut self, ino: u64, offset: u64, data: &[u8]) -> FsResult<u32> {
        if !self.writable {
            return Err(FsError::read_only("write"));
        }
        // Staged writes are flushed in file order, not in the order they were
        // made, so they must not overlap.  Flush before accepting one that does.
        let end = offset.saturating_add(data.len() as u64);
        let overlaps = self.open_files.get(&ino).is_some_and(|oi| {
            oi.staged_writes
                .iter()
                .any(|(o, d)| offset < o + d.len() as u64 && *o < end)
        });
        if overlaps {
            self.flush_inode(ino)?;
        }
        let oi = self
            .open_files
            .get_mut(&ino)
            .ok_or_else(|| no_entry(b"an inode the kernel has not looked up"))?;

        #[allow(clippy::unnecessary_cast)]
        if (oi.dinode.di_core.di_mode as u32) & S_IFMT as u32 != S_IFREG as u32 {
            return Err(FsError::invalid(
                libc::EBADF,
                "only regular files can be written to",
            ));
        }
        if oi.dinode.is_realtime() {
            return Err(FsError::unsupported(
                "writing to a file on a real-time device",
            ));
        }
        // The two fork formats that hold a mapping from logical blocks to
        // physical ones.  Anything else -- a local fork, a device inode -- has
        // no mapping to consult, and writing into it would be a guess.
        let format = oi.dinode.di_core.di_format;
        if !matches!(format, XfsDinodeFmt::Extents | XfsDinodeFmt::Btree) {
            return Err(FsError::unsupported(format!(
                "writing to a data fork in format {format:?}"
            )));
        }

        // Writing into a file whose mapping is a B+tree is allowed, and the reason
        // it used not be allowed is worth keeping: a b-map record's data-block
        // field was not attributed, so the reader returned a provisional value and
        // a write through a value known to be provisional is a write to an
        // arbitrary block.
        //
        // It **is** attributed now -- `btree.rs`, two 64-bit words with the block
        // number split across them, checked by re-encoding a leaf and getting the
        // file system's own bytes back -- so the reason has gone and the refusal
        // with it.  What replaces it is not a blank cheque but a test: the write
        // path below resolves the extent through the same reader that reads it, and
        // `xfs_repair` is what says whether the result is a file system.

        let size = u64::try_from(oi.dinode.fsize()).map_err(FsError::from)?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| FsError::invalid(libc::EFBIG, "write runs past the end of the file"))?;
        if data.is_empty() {
            return Ok(0);
        }
        if end > size {
            // Past the end of the file the write has to *become* part of the
            // file: blocks allocated, extents recorded, and a size to match.
            //
            // With delayed allocation, the write is staged in memory: the data
            // is held in [`OpenInode::staged_writes`] and the file size is
            // updated at flush time (not here), so that `write_blocks`
            // sees the *original* size when it computes how many blocks to
            // allocate.

            let blocksize = u64::from(self.sb.sb_blocksize);
            let write_first = offset / blocksize;
            let last_needed = end.div_ceil(blocksize);
            let old_last = size.div_ceil(blocksize);
            let first_new = write_first.max(old_last);
            let needed = last_needed - first_new;

            // Reserve blocks in the global counter to prevent overcommit.
            let free = self.sb.sb_fdblocks;
            if !self.reserved_blocks.try_reserve(needed, free) {
                return Err(FsError::NoSpace);
            }

            oi.reserved += needed;

            // Stage the raw write for the flush path.  The in-memory inode size
            // is NOT updated here — write_blocks will set it at commit time.
            oi.staged_writes.push((offset, data.to_vec()));

            // Record the dirty range in DelayedAlloc for accounting.
            let block_size = usize::try_from(blocksize).expect("blocksize fits in usize");
            let _ =
                oi.delayed
                    .stage_write(first_new, needed, vec![0u8; needed as usize * block_size]);

            debug!("staged write ino {ino}: offset {offset} end {end} needed {needed} blocks",);
            return Ok(data.len() as u32);
        }

        self.write_blocks(ino, offset, data)?;
        Ok(data.len() as u32)
    }
}

impl Filesystem for Volume {
    // `statx`, `tmpfile` and `syncfs` are not overridden.  None of them existed
    // in fuser 0.18, so their default `ENOSYS` reply is the behavior callers
    // already had: `statx` falls back to `getattr`, `O_TMPFILE` returns
    // `EOPNOTSUPP`, and `syncfs` is advisory.  Implementing them would add
    // filesystem functionality this task does not ask for.
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let s = &mut *self.state.write().unwrap();
        if name.as_bytes().len() > 255 {
            reply.error(Errno::ENAMETOOLONG);
            return;
        }
        match s.open_files.get_mut(&u64::from(parent)) {
            Some(_parent_oi) => {}
            None => {
                reply.error(Errno::ENOENT);
                return;
            }
        }
        let parent_oi = s.open_files.get_mut(&u64::from(parent)).unwrap();
        let dirsize = s.sb.sb_blocksize << s.sb.sb_dirblklog;
        s.device.set_bufsize(dirsize as usize);
        let dir = parent_oi.dinode.get_dir(s.device.by_ref(), &s.sb);
        match dir.lookup(s.device.by_ref(), &s.sb, name) {
            Ok(ino) => {
                // ".." can lead to the root, which FUSE knows as inode 1.
                // Under its own number it would look like a second directory,
                // and the kernel could not walk up to the mount point.
                let ino = if ino == s.sb.sb_rootino { 1 } else { ino };
                let ttl = s.ttl();
                let generation = s.open_inode(ino).dinode.di_core.di_gen;
                match s.attr_of(ino) {
                    Ok(attr) => {
                        // We don't need to report the inode generation since this is a read-only
                        // file system.  But we'll do it anyway.
                        reply.entry(&ttl, &attr, Generation(generation.into()))
                    }
                    Err(err) => reply.error(Errno::from_i32(err)),
                }
            }
            Err(err) => reply.error(Errno::from_i32(err)),
        }
    }

    fn lseek(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: i64,
        whence: i32,
        reply: ReplyLseek,
    ) {
        let s = &mut *self.state.write().unwrap();
        let uoffset = if let Ok(offs) = u64::try_from(offset) {
            offs
        } else {
            reply.error(Errno::EINVAL);
            return;
        };

        if let Err(e) = s.flush_inode(u64::from(ino)) {
            reply.error(e.to_errno());
            return;
        }
        let oi = &mut s.open_files.get_mut(&u64::from(ino)).unwrap();
        if offset > oi.dinode.fsize() {
            reply.error(Errno::ENXIO);
            return;
        }

        match oi.dinode.lseek(s.device.by_ref(), uoffset, whence) {
            Ok(ofs) => reply.offset(i64::try_from(ofs).unwrap()),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        let s = &mut *self.state.write().unwrap();
        if ino == INodeNo::ROOT {
            // Special case: since fusefs never does a lookup for the root
            // inode, its FORGETs may be "unmatched"
            return;
        }
        match s.open_files.get_mut(&u64::from(ino)) {
            Some(oi) => {
                oi.count -= nlookup;
                if oi.count == 0 {
                    s.open_files.remove(&u64::from(ino));
                    s.reclaim_if_closed(u64::from(ino));
                } else {
                    tracing::debug!("Partial forget for ino {}", ino);
                }
            }
            None => warn!("Forget without lookup for inode {}", ino),
        }
    }

    fn destroy(&self) {
        let s = &mut *self.state.write().unwrap();
        for ino in std::mem::take(&mut s.unlinked) {
            if let Err(e) = s.reclaim(ino) {
                warn!("inode {ino}: freeing it at unmount failed: {e}");
            }
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let s = self.state.read().unwrap();
        let ttl = s.ttl();
        match s.attr_of(u64::from(ino)) {
            Ok(attr) => reply.attr(&ttl, &attr),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    #[allow(clippy::unnecessary_cast)]
    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        // xfuse never negotiates FUSE_HANDLE_KILLPRIV_V2 in `init`, so the
        // kernel never sets this; it clears suid/sgid itself via the VFS.  The
        // parameter is accepted to satisfy the trait and deliberately ignored.
        _kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        if parent == INodeNo::ROOT {
            reply.error(Errno::EPERM);
            return;
        }
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 255 {
            if name_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"." || name_bytes == b".." {
            reply.error(Errno::EEXIST);
            return;
        }

        // The new inode's owner comes from the `Owner` the kernel passes to this
        // request, not from the daemon's credentials and not from the caller's
        // ids read back off the request.  The kernel computes the owner (it
        // accounts for setgid inheritance and, on an idmapped mount, the
        // mount's idmapping) and it is the only value that is correct for
        // every caller.  Earlier builds hard-coded both to root here, so a
        // file or directory created by a non-root user came back owned by
        // root; using `owner` fixes that without changing the read path.
        //
        // Extract superblock values needed during the transaction.
        let sb = s.sb;
        let parent_ino = s.xfs_ino(u64::from(parent));

        // 1. Allocate an inode number (within existing chunk if possible)
        let agno = s.alloc_group_for_new_inode(parent_ino);
        let file_mode = (mode as u16) | (S_IFREG as u16);
        let uid = owner.uid;
        let gid = owner.gid;

        let mut tx = s.begin();
        let new_xfs_ino =
            match State::allocate_inode_in_group(&mut tx, &sb, agno, file_mode, uid, gid) {
                Ok(ino) => ino,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
        let new_ino = State::make_fuse_ino_static(new_xfs_ino, &sb);

        // 2. Initialize the new inode
        let inode_offset = sb.inode_offset(new_xfs_ino);
        let inode_size = sb.inode_size();
        let mut raw = RawDinode::unused(inode_size);
        raw.set_version(RawDinode::version_for(inode_size));
        raw.set_mode(file_mode);
        raw.set_nlink(1);
        raw.set_uid(uid);
        raw.set_gid(gid);
        raw.set_size(0);
        raw.set_format(XfsDinodeFmt::Extents as u8);
        raw.set_forkoff(0);
        raw.set_magic(XFS_DINODE_MAGIC);
        // A newly allocated inode must have next_unlinked set to the end-of-list
        // marker (0xffffffff), not zero.  Zero triggers "bad next_unlinked 0x0".
        raw.set_next_unlinked();
        // Attribute fork format: 2 (Extents) to match data fork, with
        // forkoff=0 indicating no attribute fork space is allocated.
        raw.set_aformat(XfsDinodeFmt::Extents as u8);
        let now = std::time::SystemTime::now();
        raw.set_mtime(now);
        raw.set_ctime(now);
        raw.set_atime(now);
        raw.finalise();

        // Write the inode
        if let Err(e) = tx.write_bytes(inode_offset, raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 3. Insert directory entry in parent
        let parent_offset = sb.inode_offset(parent_ino);
        let parent_inode_size = sb.inode_size();
        let parent_bytes = match tx.read_bytes(parent_offset, parent_inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut parent_raw = match RawDinode::from_bytes(parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Parent must be a shortform directory

        let mut dir = match dir_store::load(&mut tx, &sb, &parent_raw) {
            Ok(d) => d,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let first_offset = if dir.entries.is_empty() {
            ShortformDirectory::first_entry_offset(&sb)
        } else {
            dir.entries.last().unwrap().offset + SF_OFFSET_STEP
        };
        if let Err(e) = dir.add(name_bytes, XFS_DIR3_FT_REG_FILE, new_xfs_ino, first_offset) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Update parent timestamps and size
        parent_raw.set_mtime(now);
        parent_raw.set_ctime(now);
        if let Err(e) = dir_store::store(&mut tx, &sb, &mut parent_raw, parent_ino, &dir) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }
        parent_raw.finalise();

        if let Err(e) = tx.write_bytes(parent_offset, parent_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 5. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));

        let ttl = s.ttl();

        // 4. Add inode to open files (after commit, so we can borrow self again)
        let mut dev = BlockReader::from_device(s.device.device());
        let oi = s.open_inode(new_ino);
        oi.dinode = Dinode::from_bytes(raw.as_bytes(), &sb, new_xfs_ino);
        match (oi.dinode.di_core.di_mode as u32) & (S_IFMT as u32) {
            t if t == S_IFDIR as u32 => {
                dev.set_bufsize((sb.sb_blocksize << sb.sb_dirblklog) as usize);
                let _ = oi.dinode.get_dir(dev.by_ref(), &sb);
            }
            t if t == S_IFREG as u32 => {
                let _ = oi.dinode.get_file();
            }
            _ => {}
        }

        let attr = oi.dinode.di_core.stat(new_ino).expect("new inode stat");
        let handle = s.next_handle;
        s.next_handle += 1;
        s.handles.insert(
            handle,
            OpenFile {
                ino:   new_ino,
                flags: libc::O_RDWR,
            },
        );
        reply.created(
            &ttl,
            &attr,
            Generation(0),
            FileHandle(handle),
            FopenFlags::FOPEN_KEEP_CACHE,
        );
    }

    #[allow(clippy::unnecessary_cast)]
    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        rdev: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        if parent == INodeNo::ROOT {
            reply.error(Errno::EPERM);
            return;
        }
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 255 {
            if name_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"." || name_bytes == b".." {
            reply.error(Errno::EEXIST);
            return;
        }

        // Only device files, FIFOs, and sockets are valid for mknod
        let file_type = mode & S_IFMT as u32;
        if file_type != libc::S_IFBLK as u32
            && file_type != libc::S_IFCHR as u32
            && file_type != libc::S_IFIFO as u32
            && file_type != libc::S_IFSOCK as u32
        {
            reply.error(Errno::EINVAL);
            return;
        }

        let sb = s.sb;
        let parent_ino = s.xfs_ino(u64::from(parent));

        let agno = s.alloc_group_for_new_inode(parent_ino);
        let uid = owner.uid;
        let gid = owner.gid;

        let mut tx = s.begin();
        let new_xfs_ino =
            match State::allocate_inode_in_group(&mut tx, &sb, agno, mode as u16, uid, gid) {
                Ok(ino) => ino,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
        let new_ino = State::make_fuse_ino_static(new_xfs_ino, &sb);

        // Initialize the new inode as a device/FIFO/socket inode
        let inode_offset = sb.inode_offset(new_xfs_ino);
        let inode_size = sb.inode_size();
        let mut raw = RawDinode::unused(inode_size);
        raw.set_version(RawDinode::version_for(inode_size));
        raw.set_mode(mode as u16);
        raw.set_nlink(1);
        raw.set_uid(uid);
        raw.set_gid(gid);
        raw.set_size(0);
        raw.set_format(XfsDinodeFmt::Dev as u8);
        raw.set_forkoff(0);
        raw.set_magic(XFS_DINODE_MAGIC);
        raw.set_next_unlinked();
        raw.set_aformat(XfsDinodeFmt::Extents as u8);
        raw.set_dev(rdev as u64);
        let now = std::time::SystemTime::now();
        raw.set_mtime(now);
        raw.set_ctime(now);
        raw.set_atime(now);
        raw.finalise();

        if let Err(e) = tx.write_bytes(inode_offset, raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Insert directory entry in parent
        let parent_offset = sb.inode_offset(parent_ino);
        let parent_bytes = match tx.read_bytes(parent_offset, inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut parent_raw = match RawDinode::from_bytes(parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let dir_type = match file_type {
            x if x == libc::S_IFBLK as u32 => XFS_DIR3_FT_BLKDEV,
            x if x == libc::S_IFCHR as u32 => XFS_DIR3_FT_CHRDEV,
            x if x == libc::S_IFIFO as u32 => XFS_DIR3_FT_FIFO,
            x if x == libc::S_IFSOCK as u32 => XFS_DIR3_FT_SOCK,
            _ => XFS_DIR3_FT_UNKNOWN,
        };

        let mut dir = match dir_store::load(&mut tx, &sb, &parent_raw) {
            Ok(d) => d,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let first_offset = if dir.entries.is_empty() {
            ShortformDirectory::first_entry_offset(&sb)
        } else {
            dir.entries.last().unwrap().offset + SF_OFFSET_STEP
        };
        if let Err(e) = dir.add(name_bytes, dir_type, new_xfs_ino, first_offset) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        parent_raw.set_ctime(now);
        if let Err(e) = dir_store::store(&mut tx, &sb, &mut parent_raw, parent_ino, &dir) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }
        parent_raw.finalise();

        if let Err(e) = tx.write_bytes(parent_offset, parent_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));

        let ttl = s.ttl();
        let mut dev = BlockReader::from_device(s.device.device());
        let oi = s.open_inode(new_ino);
        oi.dinode = Dinode::from_bytes(raw.as_bytes(), &sb, new_xfs_ino);
        match (oi.dinode.di_core.di_mode as u32) & (S_IFMT as u32) {
            t if t == S_IFDIR as u32 => {
                dev.set_bufsize((sb.sb_blocksize << sb.sb_dirblklog) as usize);
                let _ = oi.dinode.get_dir(dev.by_ref(), &sb);
            }
            t if t == S_IFREG as u32 => {
                let _ = oi.dinode.get_file();
            }
            _ => {}
        }
        let attr = oi.dinode.di_core.stat(new_ino).expect("new inode stat");
        reply.entry(&ttl, &attr, Generation(0));
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 255 {
            if name_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"." || name_bytes == b".." {
            reply.error(Errno::EINVAL);
            return;
        }

        let sb = s.sb;
        let parent_ino = s.xfs_ino(u64::from(parent));

        // Look up the child inode in the parent directory
        let parent_oi = match s.open_files.get_mut(&u64::from(parent)) {
            Some(oi) => oi,
            None => {
                reply.error(Errno::ENOENT);
                return;
            }
        };

        // Get the child inode number
        let name_os = OsStr::from_bytes(name_bytes);
        let child_xfs_ino = match parent_oi.dinode.get_dir(s.device.by_ref(), &sb).lookup(
            s.device.by_ref(),
            &sb,
            name_os,
        ) {
            Ok(ino) => ino,
            Err(_) => {
                reply.error(Errno::ENOENT);
                return;
            }
        };
        let _child_ino = s.make_fuse_ino(child_xfs_ino);
        // The name can go even if the data cannot be written.
        if let Err(e) = s.flush_inode(_child_ino) {
            warn!("inode {_child_ino}: flush before unlink failed: {e}");
        }

        // Read the child inode
        let child_offset = sb.inode_offset(child_xfs_ino);
        let child_size = sb.inode_size();
        let mut child_bytes = vec![0u8; child_size];
        if s.device
            .device()
            .read_at(&mut child_bytes, child_offset)
            .is_err()
        {
            reply.error(Errno::EIO);
            return;
        }
        let mut child_raw = match RawDinode::from_bytes(child_bytes) {
            Ok(r) => r,
            Err(_) => {
                reply.error(Errno::EIO);
                return;
            }
        };

        // Check it's a regular file (not a directory)
        let mode = child_raw.mode();
        #[allow(clippy::unnecessary_cast)]
        if (mode as u32 & S_IFMT as u32) == S_IFDIR as u32 {
            reply.error(Errno::EISDIR);
            return;
        }

        let mut tx = s.begin();

        // 1. Remove directory entry from parent
        {
            let inode_offset = sb.inode_offset(parent_ino);
            let bytes = match tx.read_bytes(inode_offset, sb.inode_size()) {
                Ok(b) => b,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
            let mut raw = match RawDinode::from_bytes(bytes) {
                Ok(r) => r,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
            let mut dir = match dir_store::load(&mut tx, &sb, &raw) {
                Ok(d) => d,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
            if let Err(e) = dir.remove(name_bytes) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            let now = std::time::SystemTime::now();
            if let Err(e) = dir_store::store(&mut tx, &sb, &mut raw, parent_ino, &dir) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            raw.set_mtime(now);
            raw.set_ctime(now);
            raw.finalise();
            if let Err(e) = tx.write_bytes(inode_offset, raw.as_bytes()) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        }

        // 2. Decrement link count
        let nlink = child_raw.nlink().saturating_sub(1);
        child_raw.set_nlink(nlink);

        // 3. The inode itself is freed once nothing references it.
        let now = std::time::SystemTime::now();
        child_raw.set_ctime(now);
        child_raw.finalise();

        // 4. Write the child inode
        let child_offset = sb.inode_offset(child_xfs_ino);
        if let Err(e) = tx.write_bytes(child_offset, child_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 5. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));
        if nlink > 0 {
            s.refresh_inode(_child_ino);
        } else {
            s.drop_unnamed(_child_ino);
        }

        reply.ok();
    }

    #[allow(clippy::unnecessary_cast)]
    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 255 {
            if name_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"." || name_bytes == b".." {
            reply.error(Errno::EEXIST);
            return;
        }

        let sb = s.sb;
        let has_ftype = sb.has_ftype();
        let parent_ino = s.xfs_ino(u64::from(parent));

        // 1. Allocate an inode for the new directory
        let agno = s.alloc_group_for_new_inode(parent_ino);
        let dir_mode = (mode as u16) | (S_IFDIR as u16);
        let uid = owner.uid;
        let gid = owner.gid;

        let mut tx = s.begin();
        let new_xfs_ino =
            match State::allocate_inode_in_group(&mut tx, &sb, agno, dir_mode, uid, gid) {
                Ok(ino) => ino,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
        let new_ino = State::make_fuse_ino_static(new_xfs_ino, &sb);

        // 2. Initialize the new directory inode
        let inode_offset = sb.inode_offset(new_xfs_ino);
        let inode_size = sb.inode_size();
        let mut raw = RawDinode::unused(inode_size);
        raw.set_version(RawDinode::version_for(inode_size));
        raw.set_mode(dir_mode);
        raw.set_nlink(2); // . and ..
        raw.set_uid(uid);
        raw.set_gid(gid);
        raw.set_size(0);
        raw.set_format(XfsDinodeFmt::Local as u8);
        raw.set_forkoff(0);
        raw.set_magic(XFS_DINODE_MAGIC);
        raw.set_next_unlinked();
        raw.set_aformat(XfsDinodeFmt::Extents as u8);
        let now = std::time::SystemTime::now();
        raw.set_mtime(now);
        raw.set_ctime(now);
        raw.set_atime(now);
        raw.finalise();

        // 3. Create shortform directory.  In XFS shortform format, `.` and `..`
        // are NOT stored on disk: `.` is the directory's own inode, and `..`
        // is the parent directory's inode, recorded in the header's parent
        // field.  The entries array holds only non-dot entries.
        let mut dir = ShortformDirectory::new(has_ftype);
        dir.parent = parent_ino;

        // Write directory data into the inode
        if let Err(e) = raw.set_data_bytes(dir.serialize().as_slice()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Write the new directory inode
        if let Err(e) = tx.write_bytes(inode_offset, raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 4. Insert directory entry in parent
        let parent_offset = sb.inode_offset(parent_ino);
        let parent_inode_size = sb.inode_size();
        let parent_bytes = match tx.read_bytes(parent_offset, parent_inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut parent_raw = match RawDinode::from_bytes(parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let mut parent_dir = match dir_store::load(&mut tx, &sb, &parent_raw) {
            Ok(d) => d,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let first_offset = if parent_dir.entries.is_empty() {
            ShortformDirectory::first_entry_offset(&sb)
        } else {
            parent_dir.entries.last().unwrap().offset + SF_OFFSET_STEP
        };
        if let Err(e) = parent_dir.add(name_bytes, XFS_DIR3_FT_DIR, new_xfs_ino, first_offset) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Update parent timestamps, size, and nlink (for .. entry)
        parent_raw.set_mtime(now);
        parent_raw.set_ctime(now);
        let parent_nlink = parent_raw.nlink() + 1;
        parent_raw.set_nlink(parent_nlink);
        if let Err(e) = dir_store::store(&mut tx, &sb, &mut parent_raw, parent_ino, &parent_dir) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        if let Err(e) = tx.write_bytes(parent_offset, parent_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 5. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));

        let ttl = s.ttl();
        let mut dev = BlockReader::from_device(s.device.device());
        let oi = s.open_inode(new_ino);
        oi.dinode = Dinode::from_bytes(raw.as_bytes(), &sb, new_xfs_ino);
        match (oi.dinode.di_core.di_mode as u32) & (S_IFMT as u32) {
            t if t == S_IFDIR as u32 => {
                dev.set_bufsize((sb.sb_blocksize << sb.sb_dirblklog) as usize);
                let _ = oi.dinode.get_dir(dev.by_ref(), &sb);
            }
            t if t == S_IFREG as u32 => {
                let _ = oi.dinode.get_file();
            }
            _ => {}
        }
        let attr = oi.dinode.di_core.stat(new_ino).expect("new inode stat");
        reply.entry(&ttl, &attr, Generation(0));
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        let name_bytes = name.as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 255 {
            if name_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"." || name_bytes == b".." {
            reply.error(Errno::EINVAL);
            return;
        }

        let sb = s.sb;
        let parent_ino = s.xfs_ino(u64::from(parent));

        // Look up the child inode in the parent directory
        let parent_oi = match s.open_files.get_mut(&u64::from(parent)) {
            Some(oi) => oi,
            None => {
                reply.error(Errno::ENOENT);
                return;
            }
        };

        let child_xfs_ino = match parent_oi.dinode.get_dir(s.device.by_ref(), &sb).lookup(
            s.device.by_ref(),
            &sb,
            OsStr::from_bytes(name_bytes),
        ) {
            Ok(ino) => ino,
            Err(_) => {
                reply.error(Errno::ENOENT);
                return;
            }
        };

        // Read the child inode
        let child_offset = sb.inode_offset(child_xfs_ino);
        let child_size = sb.inode_size();
        let mut child_bytes = vec![0u8; child_size];
        if s.device
            .device()
            .read_at(&mut child_bytes, child_offset)
            .is_err()
        {
            reply.error(Errno::EIO);
            return;
        }
        let mut child_raw = match RawDinode::from_bytes(child_bytes) {
            Ok(r) => r,
            Err(_) => {
                reply.error(Errno::EIO);
                return;
            }
        };

        // Check it's a directory
        let mode = child_raw.mode();
        #[allow(clippy::unnecessary_cast)]
        if (mode as u32 & S_IFMT as u32) != S_IFDIR as u32 {
            reply.error(Errno::ENOTDIR);
            return;
        }

        let mut tx = s.begin();

        // Check directory is empty (only . and .. entries)
        match dir_store::load(&mut tx, &sb, &child_raw) {
            Ok(d) if d.entries.is_empty() => (),
            Ok(_) => {
                tx.abort();
                reply.error(Errno::ENOTEMPTY);
                return;
            }
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        }

        // 1. Remove directory entry from parent
        {
            let inode_offset = sb.inode_offset(parent_ino);
            let bytes = match tx.read_bytes(inode_offset, sb.inode_size()) {
                Ok(b) => b,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
            let mut raw = match RawDinode::from_bytes(bytes) {
                Ok(r) => r,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
            let mut dir = match dir_store::load(&mut tx, &sb, &raw) {
                Ok(d) => d,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
            if let Err(e) = dir.remove(name_bytes) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            let now = std::time::SystemTime::now();
            if let Err(e) = dir_store::store(&mut tx, &sb, &mut raw, parent_ino, &dir) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            raw.set_mtime(now);
            raw.set_ctime(now);
            // Decrement parent nlink (the .. entry from child is gone)
            let parent_nlink = raw.nlink().saturating_sub(1);
            raw.set_nlink(parent_nlink);
            raw.finalise();
            if let Err(e) = tx.write_bytes(inode_offset, raw.as_bytes()) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        }

        // 2. Free the directory's data blocks (none for shortform)
        // 3. Free the inode in the inobt and update AGI/SB counts
        if let Err(e) = free_core_extents(&mut tx, &sb, &child_raw) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }
        if let Err(e) = crate::libxfuse::alloc::allocator::free_ino(&mut tx, &sb, child_xfs_ino) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }
        // Clear the inode's data
        child_raw.set_format(0);
        child_raw.set_size(0);
        child_raw.set_nblocks(0);
        child_raw.set_nlink(0);
        child_raw.set_mode(0);
        child_raw.set_uid(0);
        child_raw.set_gid(0);
        child_raw.set_next_unlinked();

        // 4. Write the child inode
        if let Err(e) = tx.write_bytes(child_offset, child_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 5. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));

        reply.ok();
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        // xfuse implements a plain rename and nothing more.  A rename flag that
        // xfuse does not implement would be silently dropped, which is worse
        // than refusing: `RENAME_NOREPLACE` promises that the target does not
        // exist and `RENAME_EXCHANGE` promises that the two names swap, and
        // doing either without that guarantee changes what the caller sees.
        // Refuse rather than misbehave, matching fuser's own advice to reply
        // EINVAL for flags a filesystem does not handle.
        if !flags.is_empty() {
            reply.error(Errno::EINVAL);
            return;
        }
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        let name_bytes = name.as_bytes();
        let newname_bytes = newname.as_bytes();
        if name_bytes.is_empty()
            || name_bytes.len() > 255
            || newname_bytes.is_empty()
            || newname_bytes.len() > 255
        {
            if name_bytes.len() > 255 || newname_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"."
            || name_bytes == b".."
            || newname_bytes == b"."
            || newname_bytes == b".."
        {
            reply.error(Errno::EINVAL);
            return;
        }

        let sb = s.sb;

        // Extract inode numbers before starting transaction to avoid borrow conflicts
        let src_parent_ino = s.xfs_ino(u64::from(parent));
        let dst_parent_ino = s.xfs_ino(u64::from(newparent));

        // Refuse to move a directory into itself.
        if parent != newparent {
            let moving = s.open_files.get_mut(&u64::from(parent)).and_then(|oi| {
                let dir = oi.dinode.get_dir(s.device.by_ref(), &sb);
                dir.lookup(s.device.by_ref(), &sb, name).ok()
            });
            if let Some(moving) = moving {
                match s.is_within(dst_parent_ino, moving) {
                    Ok(false) => {}
                    Ok(true) => return reply.error(Errno::EINVAL),
                    Err(e) => return reply.error(e.to_errno()),
                }
            }
        }

        let target = s.open_files.get_mut(&u64::from(newparent)).and_then(|oi| {
            let dir = oi.dinode.get_dir(s.device.by_ref(), &sb);
            dir.lookup(s.device.by_ref(), &sb, newname).ok()
        });
        if let Some(target) = target {
            let target = s.make_fuse_ino(target);
            if let Err(e) = s.flush_inode(target) {
                warn!("inode {target}: flush before replacing it failed: {e}");
            }
        }

        let mut tx = s.begin();

        // Read source parent directory
        let src_parent_offset = sb.inode_offset(src_parent_ino);
        let parent_inode_size = sb.inode_size();
        let src_parent_bytes = match tx.read_bytes(src_parent_offset, parent_inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut src_parent_raw = match RawDinode::from_bytes(src_parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let mut src_dir = match dir_store::load(&mut tx, &sb, &src_parent_raw) {
            Ok(d) => d,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Find the entry to move
        let entry_idx = match src_dir.entries.iter().position(|e| e.name == name_bytes) {
            Some(idx) => idx,
            None => {
                tx.abort();
                reply.error(Errno::ENOENT);
                return;
            }
        };
        let entry = src_dir.entries[entry_idx].clone();

        // 2. Read destination parent directory
        let dst_parent_offset = sb.inode_offset(dst_parent_ino);
        let dst_parent_bytes = match tx.read_bytes(dst_parent_offset, parent_inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut dst_parent_raw = match RawDinode::from_bytes(dst_parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let same_parent = src_parent_offset == dst_parent_offset;
        let mut dst_dir = if same_parent {
            std::mem::take(&mut src_dir)
        } else {
            match dir_store::load(&mut tx, &sb, &dst_parent_raw) {
                Ok(d) => d,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            }
        };

        #[allow(clippy::unnecessary_cast)]
        let is_dir = |mode: u16| mode as u32 & S_IFMT as u32 == S_IFDIR as u32;
        let moved_offset = sb.inode_offset(entry.inumber);
        let mut moved_raw = match tx
            .read_bytes(moved_offset, parent_inode_size)
            .and_then(RawDinode::from_bytes)
        {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                return reply.error(e.to_errno());
            }
        };
        let moving_dir = is_dir(moved_raw.mode());

        // An existing destination is replaced.
        let mut replaced: Option<(XfsIno, RawDinode, bool)> = None;
        if let Some(old) = dst_dir.entries.iter().find(|e| e.name == newname_bytes) {
            let old_ino = old.inumber;
            if old_ino == entry.inumber {
                // Two names for one file: POSIX says to do nothing.
                tx.abort();
                return reply.ok();
            }
            let raw = match tx
                .read_bytes(sb.inode_offset(old_ino), parent_inode_size)
                .and_then(RawDinode::from_bytes)
            {
                Ok(r) => r,
                Err(e) => {
                    tx.abort();
                    return reply.error(e.to_errno());
                }
            };
            let old_is_dir = is_dir(raw.mode());
            let refusal = match (moving_dir, old_is_dir) {
                (true, false) => Some(Errno::ENOTDIR),
                (false, true) => Some(Errno::EISDIR),
                (true, true) => {
                    let empty = dir_store::load(&mut tx, &sb, &raw)
                        .map(|d| d.entries.is_empty())
                        .unwrap_or(false);
                    (!empty).then_some(Errno::ENOTEMPTY)
                }
                (false, false) => None,
            };
            if let Some(errno) = refusal {
                tx.abort();
                return reply.error(errno);
            }
            if let Err(e) = dst_dir.remove(newname_bytes) {
                tx.abort();
                return reply.error(e.to_errno());
            }
            replaced = Some((old_ino, raw, old_is_dir));
        }

        // 3. Remove from source directory
        // When same_parent, dst_dir took src_dir's entries via mem::take.
        // When different parents, src_dir still holds the source entries.
        if let Err(e) = if same_parent {
            dst_dir.remove(name_bytes)
        } else {
            src_dir.remove(name_bytes)
        } {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 4. Add to destination directory with new name
        let first_offset = if dst_dir.entries.is_empty() {
            ShortformDirectory::first_entry_offset(&sb)
        } else {
            dst_dir.entries.last().unwrap().offset + SF_OFFSET_STEP
        };
        if let Err(e) = dst_dir.add(newname_bytes, entry.ftype, entry.inumber, first_offset) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        let now = std::time::SystemTime::now();

        // Each subdirectory's ".." is a link to its parent.
        let lost_dir = matches!(replaced, Some((_, _, true)));
        if moving_dir && !same_parent {
            src_parent_raw.set_nlink(src_parent_raw.nlink().saturating_sub(1));
            if !lost_dir {
                dst_parent_raw.set_nlink(dst_parent_raw.nlink() + 1);
            }
        } else if lost_dir {
            if same_parent {
                src_parent_raw.set_nlink(src_parent_raw.nlink().saturating_sub(1));
            } else {
                dst_parent_raw.set_nlink(dst_parent_raw.nlink().saturating_sub(1));
            }
        }

        // The moved inode changes, and a moved directory gets a new "..".
        moved_raw.set_ctime(now);
        if moving_dir && !same_parent {
            let fixed = dir_store::load(&mut tx, &sb, &moved_raw).and_then(|mut d| {
                d.parent = dst_parent_ino;
                dir_store::store(&mut tx, &sb, &mut moved_raw, entry.inumber, &d)
            });
            if let Err(e) = fixed {
                tx.abort();
                return reply.error(e.to_errno());
            }
        }
        moved_raw.finalise();
        if let Err(e) = tx.write_bytes(moved_offset, moved_raw.as_bytes()) {
            tx.abort();
            return reply.error(e.to_errno());
        }

        let mut victim = None;
        if let Some((old_ino, mut raw, old_is_dir)) = replaced {
            let nlink = if old_is_dir {
                0
            } else {
                raw.nlink().saturating_sub(1)
            };
            raw.set_nlink(nlink);
            raw.set_ctime(now);
            raw.finalise();
            if let Err(e) = tx.write_bytes(sb.inode_offset(old_ino), raw.as_bytes()) {
                tx.abort();
                return reply.error(e.to_errno());
            }
            victim = Some((old_ino, nlink));
        }

        if same_parent {
            // 5. Update the single parent directory (remove old name, add new name)
            src_parent_raw.set_mtime(now);
            src_parent_raw.set_ctime(now);
            if let Err(e) =
                dir_store::store(&mut tx, &sb, &mut src_parent_raw, src_parent_ino, &dst_dir)
            {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            if let Err(e) = tx.write_bytes(src_parent_offset, src_parent_raw.as_bytes()) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        } else {
            // 5. Update source parent
            src_parent_raw.set_mtime(now);
            src_parent_raw.set_ctime(now);
            if let Err(e) =
                dir_store::store(&mut tx, &sb, &mut src_parent_raw, src_parent_ino, &src_dir)
            {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            if let Err(e) = tx.write_bytes(src_parent_offset, src_parent_raw.as_bytes()) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }

            // 6. Update destination parent
            dst_parent_raw.set_mtime(now);
            dst_parent_raw.set_ctime(now);
            if let Err(e) =
                dir_store::store(&mut tx, &sb, &mut dst_parent_raw, dst_parent_ino, &dst_dir)
            {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
            if let Err(e) = tx.write_bytes(dst_parent_offset, dst_parent_raw.as_bytes()) {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        }

        // 7. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));
        s.invalidate_dir_cache(u64::from(newparent));
        let moved = s.make_fuse_ino(entry.inumber);
        s.refresh_inode(moved);
        if let Some((old_ino, nlink)) = victim {
            let old = s.make_fuse_ino(old_ino);
            if nlink == 0 {
                s.drop_unnamed(old);
            } else {
                s.refresh_inode(old);
            }
        }

        reply.ok();
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        let newname_bytes = newname.as_bytes();
        if newname_bytes.is_empty() || newname_bytes.len() > 255 {
            if newname_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if newname_bytes == b"." || newname_bytes == b".." {
            reply.error(Errno::EEXIST);
            return;
        }

        let sb = s.sb;
        let target_xfs_ino = s.xfs_ino(u64::from(ino));
        let newparent_xfs_ino = s.xfs_ino(u64::from(newparent));

        let mut tx = s.begin();

        // 1. Read target inode
        let target_offset = sb.inode_offset(target_xfs_ino);
        let inode_size = sb.inode_size();
        let target_bytes = match tx.read_bytes(target_offset, inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut target_raw = match RawDinode::from_bytes(target_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Check it's not a directory (can't hardlink directories)
        let mode = target_raw.mode();
        #[allow(clippy::unnecessary_cast)]
        if (mode as u32 & S_IFMT as u32) == S_IFDIR as u32 {
            tx.abort();
            reply.error(Errno::EPERM);
            return;
        }

        // 2. Read new parent directory
        let parent_offset = sb.inode_offset(newparent_xfs_ino);
        let parent_bytes = match tx.read_bytes(parent_offset, inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut parent_raw = match RawDinode::from_bytes(parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let mut dir = match dir_store::load(&mut tx, &sb, &parent_raw) {
            Ok(d) => d,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Check if name already exists
        if dir.entries.iter().any(|e| e.name == newname_bytes) {
            tx.abort();
            reply.error(Errno::EEXIST);
            return;
        }

        // 3. Add directory entry
        // On FreeBSD, S_IF* constants are u16; we need u32 for bitwise operations.
        #[allow(clippy::unnecessary_cast)]
        const S_IFMT_U32: u32 = S_IFMT as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFREG_U32: u32 = S_IFREG as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFDIR_U32: u32 = S_IFDIR as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFLNK_U32: u32 = S_IFLNK as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFCHR_U32: u32 = S_IFCHR as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFBLK_U32: u32 = S_IFBLK as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFIFO_U32: u32 = S_IFIFO as u32;
        #[allow(clippy::unnecessary_cast)]
        const S_IFSOCK_U32: u32 = S_IFSOCK as u32;

        let file_type = (mode as u32) & S_IFMT_U32;
        let ftype = if file_type == S_IFREG_U32 {
            XFS_DIR3_FT_REG_FILE
        } else if file_type == S_IFDIR_U32 {
            XFS_DIR3_FT_DIR
        } else if file_type == S_IFLNK_U32 {
            XFS_DIR3_FT_SYMLINK
        } else if file_type == S_IFCHR_U32 {
            XFS_DIR3_FT_CHRDEV
        } else if file_type == S_IFBLK_U32 {
            XFS_DIR3_FT_BLKDEV
        } else if file_type == S_IFIFO_U32 {
            XFS_DIR3_FT_FIFO
        } else if file_type == S_IFSOCK_U32 {
            XFS_DIR3_FT_SOCK
        } else {
            XFS_DIR3_FT_UNKNOWN
        };
        let first_offset = if dir.entries.is_empty() {
            ShortformDirectory::first_entry_offset(&sb)
        } else {
            dir.entries.last().unwrap().offset + SF_OFFSET_STEP
        };
        if let Err(e) = dir.add(newname_bytes, ftype, target_xfs_ino, first_offset) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 4. Update target inode: increment nlink, update ctime
        let new_nlink = target_raw.nlink() + 1;
        target_raw.set_nlink(new_nlink);
        let now = std::time::SystemTime::now();
        target_raw.set_ctime(now);
        target_raw.finalise();

        if let Err(e) = tx.write_bytes(target_offset, target_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 5. Update parent directory
        parent_raw.set_mtime(now);
        parent_raw.set_ctime(now);
        if let Err(e) = dir_store::store(&mut tx, &sb, &mut parent_raw, newparent_xfs_ino, &dir) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }
        if let Err(e) = tx.write_bytes(parent_offset, parent_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 6. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(newparent));
        #[cfg(not(target_os = "freebsd"))]
        s.open_inode(u64::from(ino));
        s.refresh_inode(u64::from(ino));

        // Return entry for new link
        let ttl = s.ttl();
        // Need to decode target inode with Dinode for stat
        let target_dinode = Dinode::from_bytes(target_raw.as_bytes(), &sb, target_xfs_ino);
        let attr = target_dinode
            .di_core
            .stat(target_xfs_ino)
            .expect("target inode stat");
        reply.entry(&ttl, &attr, Generation(0));
    }

    #[allow(clippy::unnecessary_cast)]
    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }
        let name_bytes = name.as_bytes();
        let target_bytes = target.as_os_str().as_bytes();
        if name_bytes.is_empty() || name_bytes.len() > 255 {
            if name_bytes.len() > 255 {
                reply.error(Errno::ENAMETOOLONG);
            } else {
                reply.error(Errno::EINVAL);
            }
            return;
        }
        if name_bytes == b"." || name_bytes == b".." {
            reply.error(Errno::EEXIST);
            return;
        }
        if target_bytes.len() >= 1024 {
            reply.error(Errno::ENAMETOOLONG);
            return;
        }

        let sb = s.sb;
        let parent_ino = s.xfs_ino(u64::from(parent));

        // 1. Allocate an inode for the symlink
        let agno = s.alloc_group_for_new_inode(parent_ino);
        let symlink_mode = (S_IFLNK | 0o777) as u16; // symlinks typically have 777 permissions
        let uid = owner.uid;
        let gid = owner.gid;

        let mut tx = s.begin();
        let new_xfs_ino =
            match State::allocate_inode_in_group(&mut tx, &sb, agno, symlink_mode, uid, gid) {
                Ok(ino) => ino,
                Err(e) => {
                    tx.abort();
                    reply.error(e.to_errno());
                    return;
                }
            };
        let new_ino = State::make_fuse_ino_static(new_xfs_ino, &sb);

        // 2. Initialize the new symlink inode
        let inode_offset = sb.inode_offset(new_xfs_ino);
        let inode_size = sb.inode_size();
        let mut raw = RawDinode::unused(inode_size);
        raw.set_version(RawDinode::version_for(inode_size));
        raw.set_mode(symlink_mode);
        raw.set_nlink(1);
        raw.set_uid(uid);
        raw.set_gid(gid);
        raw.set_size(target_bytes.len() as i64);
        raw.set_format(XfsDinodeFmt::Local as u8);
        raw.set_forkoff(0);
        raw.set_magic(XFS_DINODE_MAGIC);
        raw.set_next_unlinked();
        raw.set_aformat(XfsDinodeFmt::Extents as u8);
        let now = std::time::SystemTime::now();
        raw.set_mtime(now);
        raw.set_ctime(now);
        raw.set_atime(now);

        // Store symlink target in data fork (shortform)
        if let Err(e) = raw.set_data_bytes(target_bytes) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }
        raw.finalise();

        // Write the inode
        if let Err(e) = tx.write_bytes(inode_offset, raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 3. Insert directory entry in parent
        let parent_offset = sb.inode_offset(parent_ino);
        let parent_inode_size = sb.inode_size();
        let parent_bytes = match tx.read_bytes(parent_offset, parent_inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };
        let mut parent_raw = match RawDinode::from_bytes(parent_bytes) {
            Ok(r) => r,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let mut dir = match dir_store::load(&mut tx, &sb, &parent_raw) {
            Ok(d) => d,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        let first_offset = if dir.entries.is_empty() {
            ShortformDirectory::first_entry_offset(&sb)
        } else {
            dir.entries.last().unwrap().offset + SF_OFFSET_STEP
        };
        if let Err(e) = dir.add(name_bytes, XFS_DIR3_FT_SYMLINK, new_xfs_ino, first_offset) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Update parent timestamps and size
        parent_raw.set_mtime(now);
        parent_raw.set_ctime(now);
        if let Err(e) = dir_store::store(&mut tx, &sb, &mut parent_raw, parent_ino, &dir) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        if let Err(e) = tx.write_bytes(parent_offset, parent_raw.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // 4. Commit
        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        s.invalidate_dir_cache(u64::from(parent));

        let ttl = s.ttl();
        let mut dev = BlockReader::from_device(s.device.device());
        let oi = s.open_inode(new_ino);
        oi.dinode = Dinode::from_bytes(raw.as_bytes(), &sb, new_xfs_ino);
        match (oi.dinode.di_core.di_mode as u32) & (S_IFMT as u32) {
            t if t == S_IFDIR as u32 => {
                dev.set_bufsize((sb.sb_blocksize << sb.sb_dirblklog) as usize);
                let _ = oi.dinode.get_dir(dev.by_ref(), &sb);
            }
            t if t == S_IFREG as u32 => {
                let _ = oi.dinode.get_file();
            }
            _ => {}
        }
        let attr = oi.dinode.di_core.stat(new_ino).expect("new inode stat");
        reply.entry(&ttl, &attr, Generation(0));
    }

    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Open handles are only useful, and only correct, if the kernel sends
        // them.  A read-only mount has no reason to keep any, so it still asks
        // for the zero-message form and gets out of the open call entirely.
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            if config
                .add_capabilities(InitFlags::FUSE_NO_OPEN_SUPPORT)
                .is_ok()
            {
                self.no_open.store(true, Ordering::Release);
            }
            if config
                .add_capabilities(InitFlags::FUSE_NO_OPENDIR_SUPPORT)
                .is_ok()
            {
                self.no_opendir.store(true, Ordering::Release);
            }
        }
        let _ =
            config.add_capabilities(InitFlags::FUSE_ASYNC_READ | InitFlags::FUSE_EXPORT_SUPPORT);
        // Negotiate BSD `flock(2)` forwarding: without this the FreeBSD/Linux
        // kernel applies flock() locally and never calls `flock()`.  The
        // filesystem then owns cross-process/cross-handle locking (see
        // `flock` and `flock_locks`).
        let _ = config.add_capabilities(InitFlags::FUSE_FLOCK_LOCKS);
        Ok(())
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: fuser::ReplyData) {
        let s = self.state.read().unwrap();
        let mut device = BlockReader::from_device(s.device.device());
        device.set_bufsize(s.sb.sb_blocksize as usize);
        reply.data(
            s.open_files
                .get(&u64::from(ino))
                .expect("readlink before lookup")
                .dinode
                .get_link_data(device.by_ref(), &s.sb)
                .as_bytes(),
        );
    }

    /// Open a file, handing back a handle that later operations use.
    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        // Ignored: xfuse does not negotiate FUSE_HANDLE_KILLPRIV_V2 in `init`,
        // so the kernel never clears suid/sgid on the filesystem's behalf and
        // never reports it here.
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let s = &mut *self.state.write().unwrap();
        if self.no_open.load(Ordering::Acquire) {
            reply.error(Errno::ENOSYS);
            return;
        }
        let handle = s.next_handle;
        s.next_handle += 1;
        s.handles.insert(
            handle,
            OpenFile {
                ino:   u64::from(ino),
                flags: flags.0,
            },
        );
        reply.opened(FileHandle(handle), FopenFlags::FOPEN_KEEP_CACHE)
    }

    /// Write into a file that is already open.
    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let s = &mut *self.state.write().unwrap();
        // A write has to be against a file the kernel actually opened for
        // writing.  Anything else is a request that does not make sense, and
        // answering it would mean writing to a file nobody asked us to write.
        match s.handles.get(&u64::from(fh)) {
            Some(of) if of.ino == u64::from(ino) => {
                if of.flags & libc::O_ACCMODE == libc::O_RDONLY {
                    reply.error(Errno::EBADF);
                    return;
                }
            }
            Some(_) => {
                reply.error(Errno::EBADF);
                return;
            }
            None => {
                reply.error(Errno::EBADF);
                return;
            }
        }
        match s.write_data(u64::from(ino), offset, data) {
            Ok(n) => reply.written(n),
            Err(e) => {
                warn!(
                    "write of {} bytes to inode {ino} at {offset} failed: {e}",
                    data.len()
                );
                reply.error(e.to_errno())
            }
        }
    }

    /// Change a file's attributes.
    ///
    /// Only the size is honoured, and only as a truncation or a sparse extension:
    /// everything else in a `setattr` -- the mode, the owner, the times -- is a
    /// thing this file system does not do yet, and saying so is better than
    /// acknowledging the call and changing nothing.
    ///
    /// It answers `ENOTSUP` rather than `EOPNOTSUPP`'s more specific siblings so
    /// that a caller which does not ask for anything specific is told plainly that
    /// the operation is not available, rather than being left to guess which part
    /// of it was refused.
    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        ctime: Option<std::time::SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<std::time::SystemTime>,
        chgtime: Option<std::time::SystemTime>,
        _bkuptime: Option<std::time::SystemTime>,
        flags: Option<BsdFileFlags>,
        // Ignored: xfuse does not negotiate FUSE_HANDLE_KILLPRIV_V2 in `init`,
        // so the kernel handles suid/sgid clearing itself and never reports it.
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let s = &mut *self.state.write().unwrap();
        let _ = fh;
        // Data past the new end of a file does not have to be written first.
        if let Some(wanted) = size {
            s.discard_staged_from(u64::from(ino), wanted);
        }
        // Flushing staged data updates the timestamps, so it has to happen
        // before any that the caller is about to set.
        if let Err(e) = s.flush_inode(u64::from(ino)) {
            warn!("inode {ino}: flush before setattr failed: {e}");
            return reply.error(e.to_errno());
        }
        // The kernel sends only the fields the caller actually asked to change, so
        // a request that mentions one of them is a request for it.  What this file
        // system cannot do is refused rather than acknowledged and ignored, which
        // would leave the caller believing something it did not get.
        //
        // The three timestamps it does not keep -- creation, attribute change and
        // backup -- are fields a version 4 inode does not have in the first place,
        // so a caller that sets them on this image is asking for something the
        // on-disk format cannot hold.
        let mut refused = Vec::new();
        if _crtime.is_some() {
            refused.push("the creation time");
        }
        if _bkuptime.is_some() {
            refused.push("the backup time");
        }
        if !refused.is_empty() {
            warn!(
                "inode {ino}: cannot set {} on a file system whose inodes do not carry them; \
                 refusing the request",
                refused.join(", ")
            );
            return reply.error(Errno::ENOTSUP);
        }
        let wants_metadata = mode.is_some()
            || uid.is_some()
            || gid.is_some()
            || chgtime.is_some()
            || flags.is_some();

        // A size change is the one field with real work behind it, and it refuses
        // what it cannot do itself -- a file whose mapping is a B+tree, for one --
        // so its error is the caller's error rather than this wrapper's.
        if let Some(wanted) = size {
            let current = match s.open_files.get_mut(&u64::from(ino)) {
                Some(oi) => oi.dinode.fsize() as u64,
                None => return reply.error(Errno::ENOENT),
            };
            if let Err(e) = s.truncate(u64::from(ino), wanted) {
                warn!("truncating inode {ino} from {current} to {wanted} failed: {e}");
                return reply.error(e.to_errno());
            }
        }

        // The rest is an inode update: the fields the caller named, and the status
        // change time that goes with every one of them.  `SystemTime::now()` for a
        // `TimeOrNow::Now`, and the named instant otherwise.
        let now = std::time::SystemTime::now();
        let stamp = |t: fuser::TimeOrNow| match t {
            fuser::TimeOrNow::SpecificTime(s) => s,
            fuser::TimeOrNow::Now => now,
        };
        let wants_inode = mode.is_some()
            || uid.is_some()
            || gid.is_some()
            || atime.is_some()
            || mtime.is_some()
            || ctime.is_some()
            || chgtime.is_some()
            || flags.is_some();
        if wants_inode {
            if !s.open_files.contains_key(&u64::from(ino)) && ino != INodeNo::ROOT {
                return reply.error(Errno::ENOENT);
            }
            let xfs_ino = s.xfs_ino(u64::from(ino));
            let at = s.sb.inode_offset(xfs_ino);
            let inode_size = s.sb.inode_size();
            let mut tx = s.begin();
            let bytes = match tx.read_bytes(at, inode_size) {
                Ok(b) => b,
                Err(e) => {
                    warn!("inode {ino}: reading it at {at} failed: {e}");
                    return reply.error(e.to_errno());
                }
            };
            let mut raw = match RawDinode::from_bytes(bytes) {
                Ok(r) => r,
                Err(e) => {
                    warn!("inode {ino}: its {inode_size} bytes are not an inode: {e}");
                    return reply.error(e.to_errno());
                }
            };
            if wants_metadata {
                if let Some(caller_uid) = req.uid() {
                    if caller_uid != 0 && caller_uid != raw.uid() {
                        return reply.error(Errno::EPERM);
                    }
                }
            }
            if let Some(m) = mode {
                let requested_type = (m as u32) & (S_IFMT as u32);
                let current_type = (raw.mode() as u32) & (S_IFMT as u32);
                if requested_type != 0 && requested_type != current_type {
                    #[cfg(target_os = "freebsd")]
                    let errno = Errno::from_i32(libc::EFTYPE);
                    #[cfg(not(target_os = "freebsd"))]
                    let errno = Errno::EINVAL;
                    return reply.error(errno);
                }
                // The inode's mode field carries the **file type as well as** the
                // permissions, and `xfs_repair` checks it: writing the permission
                // bits on their own leaves `0o1234` where `0o101234` was, and repair
                // then reports `bad inode type 0` and would clear the inode.  So the
                // type is kept from what the inode already had and only the
                // permissions are taken from the request -- which is also what
                // stops a `chmod` from turning a file into a directory.
                // FreeBSD reserves the sticky bit on non-directories for root.
                #[cfg(target_os = "freebsd")]
                if m as u32 & 0o1000 != 0
                    && current_type != S_IFDIR as u32
                    && req.uid().is_some_and(|u| u != 0)
                {
                    return reply.error(Errno::from_i32(libc::EFTYPE));
                }
                let type_bits = raw.mode() & !0o7777;
                raw.set_mode(type_bits | ((m as u16) & 0o7777));
                raw.set_ctime(now);
            }
            if let Some(u) = uid {
                raw.set_uid(u);
                raw.set_ctime(now);
            }
            if let Some(g) = gid {
                raw.set_gid(g);
                raw.set_ctime(now);
            }
            if let Some(t) = atime {
                raw.set_atime(stamp(t));
                raw.set_ctime(now);
            }
            if let Some(t) = mtime {
                raw.set_mtime(stamp(t));
                raw.set_ctime(now);
            }
            if let Some(t) = chgtime {
                raw.set_ctime(t);
            } else if ctime.is_some() {
                // FreeBSD can send its cached ctime along with another change.
                // Without writeback caching the daemon owns ctime, and writing
                // the cached value back would undo the update.
                raw.set_ctime(now);
            }
            if flags.is_some() {
                raw.set_ctime(now);
            }
            raw.finalise();
            if let Err(e) = tx.write_bytes(at, raw.as_bytes()) {
                warn!("inode {ino}: writing it back failed: {e}");
                return reply.error(e.to_errno());
            }
            if let Err(e) = tx.commit() {
                warn!("inode {ino}: committing the change failed: {e}");
                return reply.error(e.to_errno());
            }
            s.refresh_inode(u64::from(ino));
        }
        s.reply_attr_of(u64::from(ino), reply)
    }

    /// Called on every close of a file descriptor.  Nothing is left to do: each
    /// write was committed before the kernel was told it had succeeded, so by
    /// the time the last descriptor is closed there is nothing in flight.
    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        // FUSE flush is synchronous: the kernel waits for this reply before
        // the close() syscall returns.  Flush any staged delayed-allocation
        // writes so the data is durable on disk.
        let s = &mut *self.state.write().unwrap();
        match s.flush_inode(u64::from(ino)) {
            Ok(()) => reply.ok(),
            Err(e) => {
                warn!("inode {}: flush failed: {e}", u64::from(ino));
                reply.error(e.to_errno())
            }
        }
    }

    /// Flush the image, if the caller wants the data to have reached the
    /// underlying storage.
    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let s = &mut *self.state.write().unwrap();
        match s.flush_inode(u64::from(ino)) {
            Ok(()) => match s.tx.device().flush() {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(Errno::from_i32(e.raw_os_error().unwrap_or(libc::EIO))),
            },
            Err(e) => {
                warn!("inode {}: fsync failed: {e}", u64::from(ino));
                reply.error(e.to_errno())
            }
        }
    }

    /// Flush directory changes, the directory analog of [`fsync`](Self::fsync).
    /// With no journal, flushing the underlying device is all there is to do.
    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let s = &mut *self.state.write().unwrap();
        let result = s.tx.device().flush();
        match result {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(Errno::from_i32(e.raw_os_error().unwrap_or(libc::EIO))),
        }
    }

    /// Acquire, convert or release a BSD `flock(2)` lock.
    ///
    /// This implements real BSD `flock` semantics and keeps them **separate**
    /// from POSIX record locking (`setlk`/`getlk`): a `flock` covers the whole
    /// file and is owned by the open file description identified by `lock_owner`
    /// (so duplicated and inherited descriptors share it, and closing a
    /// different descriptor for the same file does not release it), whereas a
    /// POSIX lock is per `(inode, pid, byte-range)` and released on any close.
    ///
    /// Semantics implemented:
    ///   * `F_RDLCK` (shared): many holders may hold it simultaneously.
    ///   * `F_WRLCK` (exclusive): conflicts with every other holder (shared or
    ///     exclusive).
    ///   * `F_UNLCK`: releases the caller's lock.
    ///   * `sleep == false` (`LOCK_NB`): reply `EWOULDBLOCK` instead of waiting
    ///     when a conflicting lock exists.  `EWOULDBLOCK` and `EAGAIN` are the
    ///     same value on every supported platform, so a single errno is used.
    ///   * `sleep == true`: block until the lock is available, without holding
    ///     the global state lock while waiting (so unrelated requests keep
    ///     being serviced); retry on a short backoff.
    ///   * A lock held by the same `lock_owner` is converted in place
    ///     (shared->exclusive or exclusive->shared), honoring contention.
    ///   * Invalid `typ` values reply `EINVAL`.
    ///
    /// Locks are advisory: holding one never denies `read`/`write`.
    fn flock(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        lock_owner: LockOwner,
        typ: i32,
        _pid: u32,
        sleep: bool,
        reply: ReplyEmpty,
    ) {
        let ino = u64::from(ino);
        // Normalize the lock type: the libc constants are `i32` on Linux but
        // `i16` on FreeBSD, and `typ` is an `i32`, so cast them once here.
        const F_RDLCK: i32 = libc::F_RDLCK as i32;
        const F_WRLCK: i32 = libc::F_WRLCK as i32;
        const F_UNLCK: i32 = libc::F_UNLCK as i32;
        // Only the whole-file lock types we understand; anything else is an
        // invalid operation combination.
        if !matches!(typ, F_RDLCK | F_WRLCK | F_UNLCK) {
            reply.error(Errno::EINVAL);
            return;
        }
        let key = (ino, lock_owner.0);

        // F_UNLCK: drop the caller's lock if any, then succeed.
        if typ == F_UNLCK {
            self.state.write().unwrap().flock_locks.remove(&key);
            reply.ok();
            return;
        }

        // Would `typ` conflict with a lock of type `held` held by a
        // *different* open file description?  An exclusive lock conflicts with
        // every other holder (shared or exclusive); a shared lock only
        // conflicts with an exclusive one.  Equal types conflict when the new
        // lock is exclusive (two exclusives from different owners cannot
        // coexist); a shared lock never conflicts with another shared lock.
        let conflicts_with = |held: i32, new: i32| -> bool {
            match (held, new) {
                (F_WRLCK, F_WRLCK) => true,
                (F_WRLCK, F_RDLCK) => true,
                (F_RDLCK, F_WRLCK) => true,
                (F_RDLCK, F_RDLCK) => false,
                _ => false,
            }
        };

        loop {
            let blocked = {
                let s = self.state.read().unwrap();
                let owned = s.flock_locks.get(&key).map(|l| l.typ);
                match owned {
                    // We hold a lock already; converting is allowed as long as
                    // the new type can be had.  Same type -> immediate success.
                    Some(current) if current == typ => false,
                    // Converting to a stronger type: check other holders.
                    Some(_) => s.flock_locks.iter().any(|(k, l)| {
                        k.0 == ino && k.1 != lock_owner.0 && conflicts_with(l.typ, typ)
                    }),
                    // No lock by this owner: check every other holder.
                    None => s.flock_locks.iter().any(|(k, l)| {
                        k.0 == ino && k.1 != lock_owner.0 && conflicts_with(l.typ, typ)
                    }),
                }
            };

            if !blocked {
                let mut s = self.state.write().unwrap();
                // Re-validate under the write lock so a concurrent
                // converter/acquirer cannot slip in between the read check and
                // the insert.
                let still_blocked = s
                    .flock_locks
                    .iter()
                    .any(|(k, l)| k.0 == ino && k.1 != lock_owner.0 && conflicts_with(l.typ, typ));
                if still_blocked {
                    drop(s);
                    if !sleep {
                        reply.error(Errno::EWOULDBLOCK);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                s.flock_locks.insert(key, FlockLock { typ });
                reply.ok();
                return;
            }

            if !sleep {
                reply.error(Errno::EWOULDBLOCK);
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Close a file handle.
    #[allow(clippy::too_many_arguments)]
    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let s = &mut *self.state.write().unwrap();
        // Flush any staged delayed-allocation writes before releasing the handle.
        if let Err(e) = s.flush_inode(u64::from(ino)) {
            warn!("inode {}: release flush failed: {e}", u64::from(ino));
        }
        s.handles.remove(&u64::from(fh));
        s.reclaim_if_closed(u64::from(ino));
        // The final close of an open file description is delivered here with
        // its `lock_owner`; drop any BSD `flock` held by that description so a
        // closed handle cannot leave a stale lock behind.  Duplicated
        // descriptors share the same `lock_owner`, but the kernel only sends
        // this release when the description's last reference goes away, and
        // an explicit `F_UNLCK` removes the lock in `flock` regardless.
        if let Some(lo) = lock_owner {
            s.flock_locks.remove(&(u64::from(ino), lo.0));
        }
        reply.ok()
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: fuser::ReplyData,
    ) {
        // Check if there are staged writes that overlap the read range.
        // If so, flush them before reading, since the staged data is not
        // yet on disk.
        //
        // C5 (concurrency): the state lock is a single `RwLock<State>`.
        // Read operations take a read lock; write operations take a write
        // lock.  There are no lock-ordering hazards because there is only
        // one lock.
        //
        // When staged data exists, we *upgrade* from a read lock to a write
        // lock.  Rust's `RwLock` does not support upgrade, so we release the
        // read guard first, acquire the write guard, flush, then re-acquire
        // the read guard.  The state may change between the release and
        // re-acquire (another writer could have flushed already), which is
        // why we check `staged_writes.is_empty()` again inside `flush_inode`.
        {
            let s = self.state.read().unwrap();
            let needs_flush = s
                .open_files
                .get(&u64::from(ino))
                .map(|oi| !oi.staged_writes.is_empty())
                .unwrap_or(false);
            if needs_flush {
                drop(s);
                let s = &mut *self.state.write().unwrap();
                if let Err(e) = s.flush_inode(u64::from(ino)) {
                    warn!("inode {}: read-time flush failed: {e}", u64::from(ino));
                    reply.error(e.to_errno());
                    return;
                }
            }
        }

        let s = self.state.read().unwrap();
        let oi = s.open_files.get(&u64::from(ino)).unwrap();

        let file = match oi.dinode.file() {
            Some(f) => f,
            None => {
                warn!("Extent map cache not populated for inode {}", ino);
                reply.error(Errno::ENOENT);
                return;
            }
        };

        let mut device = BlockReader::from_device(s.device.device());
        device.set_bufsize(s.sb.sb_blocksize as usize);

        let mut rt_reader = s
            .rt_device
            .as_ref()
            .map(|rtd| BlockReader::from_device(Arc::clone(rtd)));
        if let Some(rtd) = rt_reader.as_mut() {
            rtd.set_bufsize(s.sb.sb_blocksize as usize);
        }
        let rtdev = if oi.dinode.is_realtime() {
            if rt_reader.is_some() {
                rt_reader.as_mut().map(|r| r.by_ref())
            } else {
                warn!("Realtime device not mounted");
                reply.error(Errno::ENXIO);
                return;
            }
        } else {
            None
        };

        // FreeBSD reads a block before writing part of it, which can be wholly
        // past the end of the file.
        if i64::try_from(offset).map_or(true, |o| o >= oi.dinode.di_core.di_size) {
            reply.data(&[]);
            return;
        }

        match oi
            .dinode
            .read_cached(file, device.by_ref(), rtdev, offset as i64, size)
        {
            Ok((v, ignore)) => reply.data(&v[ignore..]),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        if self.no_opendir.load(Ordering::Acquire) {
            reply.error(Errno::ENOSYS)
        } else {
            reply.opened(FileHandle(0), FopenFlags::FOPEN_CACHE_DIR)
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let s = self.state.read().unwrap();
        let dirsize = s.sb.sb_blocksize << s.sb.sb_dirblklog;
        let oi = s.open_files.get(&u64::from(ino)).unwrap();

        let dir = match oi.dinode.dir() {
            Some(d) => d,
            None => {
                warn!("Directory cache not populated for inode {}", ino);
                reply.error(Errno::ENOENT);
                return;
            }
        };

        let mut device = BlockReader::from_device(s.device.device());
        device.set_bufsize(dirsize as usize);

        let mut off = offset as i64;
        loop {
            let res = dir.next(device.by_ref(), &s.sb, off);
            match res {
                Ok((ino, offset, kind, name)) => {
                    // FUSE requires the file system's root directory to have a
                    // fixed inode number.
                    let ino = if ino == s.sb.sb_rootino { 1 } else { ino };
                    let kind = match kind {
                        Some(kind) => kind,
                        None => {
                            // This is very inefficient.  Frequently, getattr will be called for
                            // every entry returned by readdir.  In such cases, this code will read
                            // the inode twice.  The best solution is for everybody to use the
                            // ftype option in their XFS format.
                            device.set_bufsize(s.sb.inode_size());
                            let dinode = Dinode::from(
                                device.by_ref(),
                                &s.sb,
                                if ino == 1 {
                                    s.sb.sb_rootino
                                } else {
                                    ino as XfsIno
                                },
                            );
                            match dinode.di_core.stat(ino) {
                                Ok(attr) => attr.kind,
                                Err(e) => {
                                    reply.error(Errno::from_i32(e));
                                    return;
                                }
                            }
                        }
                    };
                    let res = reply.add(INodeNo(ino), offset as u64, kind, name);
                    if res {
                        reply.ok();
                        return;
                    }
                    off = offset;
                }
                // Errors other than ENOENT should be reported to the caller.
                Err(e) => {
                    if e == libc::ENOENT {
                        reply.ok();
                    } else {
                        reply.error(Errno::from_i32(e));
                    }
                    return;
                }
            }
        }
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let s = self.state.read().unwrap();
        reply.statfs(
            s.sb.sb_dblocks - u64::from(s.sb.sb_logblocks),
            s.sb.sb_fdblocks,
            s.sb.sb_fdblocks,
            s.sb.sb_icount,
            s.sb.sb_ifree,
            s.sb.sb_blocksize,
            255,
            s.sb.sb_blocksize,
        )
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let s = &mut *self.state.write().unwrap();
        let mut nameparts = name.as_bytes().splitn(2, |c| *c == b'.');
        let _namespace = nameparts.next().unwrap();
        let name = OsStr::from_bytes(nameparts.next().unwrap());

        let oi = &mut s.open_files.get_mut(&u64::from(ino)).unwrap();
        s.device.set_bufsize(s.sb.sb_blocksize as usize);
        match oi.dinode.get_attrs(s.device.by_ref(), &s.sb) {
            Some(attrs) => match attrs.get(s.device.by_ref(), &s.sb, name) {
                Ok(value) => {
                    let len: u32 = value.len().try_into().unwrap();
                    if size == 0 {
                        reply.size(len);
                    } else if len > size {
                        reply.error(Errno::from_i32(ERANGE));
                    } else {
                        reply.data(value.as_slice())
                    }
                }
                Err(e) => reply.error(Errno::from_i32(e)),
            },
            None => {
                reply.error(Errno::from_i32(crate::libxfuse::ENOATTR));
            }
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let s = &mut *self.state.write().unwrap();
        let oi = &mut s
            .open_files
            .get_mut(&u64::from(ino))
            .expect("listxattr before lookup");
        match oi.dinode.get_attrs(s.device.by_ref(), &s.sb) {
            Some(ref mut attrs) => {
                let attrs_size = attrs.get_total_size(s.device.by_ref(), &s.sb);

                if size == 0 {
                    reply.size(attrs_size);
                    return;
                }

                if attrs_size > size {
                    reply.error(Errno::from_i32(ERANGE));
                    return;
                }

                let list = attrs.list(s.device.by_ref(), &s.sb);
                // Assert that we calculated the list size correctly.  This assertion is only
                // safe since we're a read-only file system.
                assert_eq!(
                    list.len(),
                    attrs_size as usize,
                    "size calculation was wrong!"
                );
                reply.data(list.as_slice());
            }
            None => {
                // An inode with no attribute fork has an empty list, and the two
                // ways of asking for an empty list are not the same reply.  A
                // caller that passed a buffer is asking for the names, and the
                // answer is "there are none": an empty list.  Replying with a
                // *size* instead is what `getxattr` above does only when the
                // caller passed no buffer at all, and sending it either way makes
                // Linux's `fuse_listxattr_write` fail the copy out and report
                // EIO -- which is what `lsextattr::empty` saw, for a file that
                // has no attributes to get wrong.
                if size == 0 {
                    reply.size(0);
                } else {
                    reply.data(&[]);
                }
            }
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }

        // Flush any staged delayed-allocation writes before modifying metadata.
        if let Err(e) = s.flush_inode(u64::from(ino)) {
            warn!("inode {ino}: fallocate flush failed: {e}");
            reply.error(e.to_errno());
            return;
        }

        if length == 0 {
            reply.ok();
            return;
        }

        match s.do_fallocate(u64::from(ino), offset, length, mode) {
            Ok(()) => reply.ok(),
            Err(e) => {
                warn!("inode {ino}: fallocate of {length} bytes at {offset} failed: {e}");
                reply.error(e.to_errno());
            }
        }
    }

    fn bmap(&self, _req: &Request, ino: INodeNo, blocksize: u32, idx: u64, reply: ReplyBmap) {
        let s = self.state.read().unwrap();
        if blocksize == 0 {
            reply.error(Errno::EINVAL);
            return;
        }

        let oi = match s.open_files.get(&u64::from(ino)) {
            Some(oi) => oi,
            None => {
                reply.error(Errno::ENOENT);
                return;
            }
        };

        let dinode = &oi.dinode;
        let format = dinode.di_core.di_format;
        if !matches!(format, XfsDinodeFmt::Extents | XfsDinodeFmt::Btree) {
            reply.error(Errno::ENOTSUP);
            return;
        }

        if dinode.is_realtime() {
            reply.error(Errno::ENOTSUP);
            return;
        }

        let sb = s.sb;
        let xfs_ino = s.xfs_ino(u64::from(ino));
        let inode_offset = sb.inode_offset(xfs_ino);
        let inode_size = sb.inode_size();

        // Convert file block index (idx) to file block offset
        // The FUSE bmap blocksize may differ from the filesystem blocksize
        let fs_blocksize = u64::from(sb.sb_blocksize);
        let file_block = (idx * u64::from(blocksize)) / fs_blocksize;

        let phys_block: Result<Option<XfsFsblock>, i32> = {
            let mut result = Err(libc::ENOTSUP);
            let mut device = BlockReader::from_device(s.device.device());
            match dinode.di_core.di_format {
                XfsDinodeFmt::Extents => {
                    let mut peek = vec![0u8; inode_size];
                    if let Err(_e) = s.device.device().read_at(&mut peek, inode_offset) {
                        result = Err(libc::EIO);
                    } else {
                        let mut dinode = Dinode::from_bytes(&peek, &sb, xfs_ino);
                        let file = dinode.get_file();
                        if let Ok(file) = file {
                            result = match file.lookup(device.by_ref(), &sb, file_block, false) {
                                Ok((Some(block), _)) => Ok(Some(block)),
                                Ok((None, _)) => Ok(None),
                                Err(errno) => Err(errno),
                            };
                        } else if let Err(e) = file {
                            result = Err(e);
                        }
                    }
                }
                XfsDinodeFmt::Btree => {
                    let mut peek = vec![0u8; inode_size];
                    if let Err(_e) = s.device.device().read_at(&mut peek, inode_offset) {
                        result = Err(libc::EIO);
                    } else {
                        match RawDinode::from_bytes(peek) {
                            Ok(raw_inode) => {
                                let root = match raw_inode.data_btree_root() {
                                    Ok(mut r) => {
                                        r.set_owner(xfs_ino);
                                        r
                                    }
                                    Err(e) => {
                                        result = Err(e.errno());
                                        BtreeRoot::new(
                                            BmdrBlock::default(),
                                            Vec::new(),
                                            Vec::new(),
                                            None,
                                        )
                                    }
                                };
                                if result.is_ok() {
                                    let mut buf_reader =
                                        BlockReader::from_device(s.device.device());
                                    let map_result =
                                        root.map_block(&mut buf_reader, file_block, false);
                                    result = map_result.map(|(block, _)| block);
                                }
                            }
                            Err(e) => {
                                result = Err(e.errno());
                            }
                        }
                    }
                }
                _ => {
                    result = Err(libc::ENOTSUP);
                }
            }
            result
        };

        let phys_block = match phys_block {
            Ok(block) => block,
            Err(e) => {
                reply.error(Errno::from_i32(e));
                return;
            }
        };

        let Some(phys_fsblock) = phys_block else {
            // Hole in the file
            reply.error(Errno::ENOENT);
            return;
        };

        // Convert filesystem block to device sector (512-byte sectors for BMAP)
        let sector_size = 512u64;
        let phys_offset = sb.fsb_to_offset(phys_fsblock);
        let sector = phys_offset / sector_size;

        reply.bmap(sector);
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }

        let mut nameparts = name.as_bytes().splitn(2, |c| *c == b'.');
        let _namespace = nameparts.next().unwrap();
        let name = OsStr::from_bytes(nameparts.next().unwrap());

        // Get the inode and do attribute operations before starting the transaction
        let (xfs_ino, attr_bytes) = {
            let xfs_ino = s.xfs_ino(u64::from(ino));
            let oi = &mut s.open_files.get_mut(&u64::from(ino)).unwrap();
            s.device.set_bufsize(s.sb.sb_blocksize as usize);

            // Get the attribute fork
            let attrs = match oi.dinode.get_attrs(s.device.by_ref(), &s.sb) {
                Some(attrs) => attrs,
                None => {
                    reply.error(Errno::from_i32(crate::libxfuse::ENOATTR));
                    return;
                }
            };

            // Set the attribute
            match attrs.set(s.device.by_ref(), &s.sb, name, value, flags as u32) {
                Ok(_) => {}
                Err(e) => {
                    reply.error(Errno::from_i32(e));
                    return;
                }
            }

            // Serialize the attribute fork
            let attr_bytes = match attrs.serialize(&s.sb) {
                Ok(b) => b,
                Err(e) => {
                    reply.error(Errno::from_i32(e));
                    return;
                }
            };

            (xfs_ino, attr_bytes)
        };

        // Extract superblock values needed during the transaction.
        let sb = s.sb;
        let inode_offset = sb.inode_offset(xfs_ino);
        let inode_size = sb.inode_size();

        // Start a transaction
        let mut tx = s.begin();

        // Read the raw inode bytes
        let raw_inode_bytes = match tx.read_bytes(inode_offset, inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Create a RawDinode from the bytes
        let mut raw_inode = match RawDinode::from_bytes(raw_inode_bytes) {
            Ok(ri) => ri,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Write the attribute bytes back to the inode
        if let Err(e) = raw_inode.set_attr_bytes(&attr_bytes) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Write the inode back to disk
        if let Err(e) = tx.write_bytes(inode_offset, raw_inode.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        reply.ok();
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let s = &mut *self.state.write().unwrap();
        if !s.writable {
            reply.error(Errno::EROFS);
            return;
        }

        let mut nameparts = name.as_bytes().splitn(2, |c| *c == b'.');
        let _namespace = nameparts.next().unwrap();
        let name = OsStr::from_bytes(nameparts.next().unwrap());

        // Get the inode and do attribute operations before starting the transaction
        let (xfs_ino, attr_bytes) = {
            let xfs_ino = s.xfs_ino(u64::from(ino));
            let oi = &mut s.open_files.get_mut(&u64::from(ino)).unwrap();
            s.device.set_bufsize(s.sb.sb_blocksize as usize);

            // Get the attribute fork
            let attrs = match oi.dinode.get_attrs(s.device.by_ref(), &s.sb) {
                Some(attrs) => attrs,
                None => {
                    reply.error(Errno::from_i32(crate::libxfuse::ENOATTR));
                    return;
                }
            };

            // Remove the attribute
            match attrs.remove(s.device.by_ref(), &s.sb, name) {
                Ok(_) => {}
                Err(e) => {
                    reply.error(Errno::from_i32(e));
                    return;
                }
            }

            // Serialize the attribute fork
            let attr_bytes = match attrs.serialize(&s.sb) {
                Ok(b) => b,
                Err(e) => {
                    reply.error(Errno::from_i32(e));
                    return;
                }
            };

            (xfs_ino, attr_bytes)
        };

        // Extract superblock values needed during the transaction.
        let sb = s.sb;
        let inode_offset = sb.inode_offset(xfs_ino);
        let inode_size = sb.inode_size();

        // Start a transaction
        let mut tx = s.begin();

        // Read the raw inode bytes
        let raw_inode_bytes = match tx.read_bytes(inode_offset, inode_size) {
            Ok(b) => b,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Create a RawDinode from the bytes
        let mut raw_inode = match RawDinode::from_bytes(raw_inode_bytes) {
            Ok(ri) => ri,
            Err(e) => {
                tx.abort();
                reply.error(e.to_errno());
                return;
            }
        };

        // Write the attribute bytes back to the inode
        if let Err(e) = raw_inode.set_attr_bytes(&attr_bytes) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        // Write the inode back to disk
        if let Err(e) = tx.write_bytes(inode_offset, raw_inode.as_bytes()) {
            tx.abort();
            reply.error(e.to_errno());
            return;
        }

        if let Err(e) = tx.commit() {
            reply.error(e.to_errno());
            return;
        }
        reply.ok();
    }
}

#[cfg(test)]
mod dirent_tests {
    use std::io::Write as _;

    use super::Volume;
    use crate::libxfuse::error::FsError;

    /// Inode numbers in `xfsv4.img`, measured with `xfs_db` from its root.
    const ROOT: u64 = 32;
    /// `sf` -- shortform, two files.
    const SF: u64 = 35;
    /// `block` -- 32 files in one directory block, so **not** shortform.
    const BLOCK: u64 = 65_568;

    fn open_golden(name: &str) -> Option<(tempfile::NamedTempFile, Volume)> {
        let golden = crate::libxfuse::alloc::golden(name)?;
        let mut copy = tempfile::NamedTempFile::new().ok()?;
        {
            let mut src = std::fs::File::open(&golden).ok()?;
            std::io::copy(&mut src, &mut copy).ok()?;
        }
        copy.flush().ok()?;
        let v = Volume::new(copy.path(), None, None, true, false).ok()?;
        Some((copy, v))
    }

    /// `add_dirent` refuses a directory whose data fork is not shortform.
    ///
    /// **Refuses, and writes nothing.**  Block, leaf and node directories are a
    /// different format; putting a shortform entry into one produces a directory
    /// `xfs_repair` rejects while it appears to work.  The refusal is `ENOSYS`,
    /// not `ENOSPC` -- the group may be nearly empty and no retry helps -- and not
    /// `EINVAL`, which would claim the caller asked for something malformed rather
    /// than something unimplemented.
    #[test]
    fn adding_an_entry_to_a_non_shortform_directory_is_refused() {
        let Some((_copy, v)) = open_golden("xfsv4.img") else {
            eprintln!("skipping: no unpacked xfsv4.img");
            return;
        };
        assert_ne!(ROOT, BLOCK, "these inodes should be distinct");
        match v.add_dirent(BLOCK, b"newfile", SF, 1) {
            Err(FsError::Unsupported { .. }) => {}
            Err(other) => panic!("wrong error for a non-shortform directory: {other}"),
            Ok(()) => panic!("adding an entry to a block directory was allowed"),
        }
    }

    /// `remove_dirent` refuses a name that is not there, with `ENOENT`.
    #[test]
    fn removing_an_entry_that_is_not_there_is_enoent() {
        let Some((_copy, v)) = open_golden("xfsv4.img") else {
            eprintln!("skipping: no unpacked xfsv4.img");
            return;
        };
        match v.remove_dirent(SF, b"definitely-not-here") {
            Err(FsError::Invalid { errno, .. }) if errno == libc::ENOENT => {}
            Err(other) => panic!("wrong error for a missing name: {other}"),
            Ok(()) => panic!("removing a name that is not there was allowed"),
        }
    }

    /// Neither primitive touches a directory whose format it does not handle.
    ///
    /// The refusal has to be **before** any write, not after one, because a
    /// directory mutated in two different formats is worse than one untouched --
    /// there is no undo at this level, and the transaction commits as a unit.
    #[test]
    fn a_refused_operation_leaves_the_image_byte_identical() {
        let Some((copy, v)) = open_golden("xfsv4.img") else {
            eprintln!("skipping: no unpacked xfsv4.img");
            return;
        };
        let before = std::fs::read(copy.path()).expect("reading the image");
        let _ = v.add_dirent(BLOCK, b"newfile", SF, 1);
        let _ = v.remove_dirent(SF, b"definitely-not-here");
        let after = std::fs::read(copy.path()).expect("reading the image");
        assert_eq!(before, after, "a refused operation modified the image");
    }
}
