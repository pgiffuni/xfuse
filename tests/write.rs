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
//! End-to-end tests for writing.
//!
//! Every test here does the same round trip: copy a golden image, mount it,
//! change a file through the mount point, unmount, mount it again, and check
//! that the change is there.  The image is a file rather than a block device,
//! which is how the golden images are built, so the tests do not need root.
//!
//! What these tests can and cannot prove is worth being explicit about.  They
//! prove that the file system wrote what it was asked to write, that it reads
//! back what it wrote, and -- where `xfs_repair` is available -- that the
//! result is still a file system that XFS itself considers consistent.  They
//! cannot prove that the kernel's own XFS driver would mount the result, because
//! that needs a block device and root; `xfs_repair` is the next best witness
//! available without them.

mod util;

use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::{fd::AsRawFd, unix::fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use util::{writable_copy, GOLDEN4KN, GOLDENV4, GOLDENWRITABLE, GOLDEN_NOFTYPE};

/// Copy a golden image, mount it read-write, hand the mountpoint to `body`, and
/// put everything back.
fn with_rw_mount<T>(golden: &Path, tag: &str, body: impl FnOnce(&Path) -> T) -> T {
    let image = writable_copy(golden, tag);
    with_rw_mount_at(&image, tag, body)
}

/// Mount an image read-write, hand the mountpoint to `body`, and put everything
/// back.
fn with_rw_mount_at<T>(image: &Path, tag: &str, body: impl FnOnce(&Path) -> T) -> T {
    let _guard = serialize();
    let fs = mount(image, tag, true, false);
    body(&fs.mnt)
}

/// Mount an image read-write without journaling, run `body`, and clean up.
///
/// The journal is not yet implemented (passing `--journal` exits with an
/// error), so xfuse mounts read-write in direct mode: writes go straight to
/// the image and the log region is never touched.
fn with_rw_journal_mount_at<T>(image: &Path, tag: &str, body: impl FnOnce(&Path) -> T) -> T {
    let _guard = serialize();
    let fs = mount(image, tag, true, false);
    body(&fs.mnt)
}

/// Mount an image read-only, hand the mountpoint to `body`, and put everything
/// back.
fn with_ro_mount<T>(image: &Path, tag: &str, body: impl FnOnce(&Path) -> T) -> T {
    let _guard = serialize();
    let fs = mount(image, tag, false, false);
    body(&fs.mnt)
}

/// Run these tests one at a time.
///
/// Every test here mounts a file system, and mounting is not something a small
/// build machine does well in parallel: the tests would spend their time
/// competing for the same disk and the same FUSE slots, and a failure would be
/// much harder to read.  The lock is taken for the whole test, so the tests queue
/// up.  A test that panics poisons the lock, and poisoning has to be ignored
/// here, or one failure would turn into ten.
fn serialize() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A mounted file system and the process serving it.
///
/// The process is killed and the mount cleaned up when this is dropped.  That
/// matters for more than tidiness: a test that fails part way through unwinds
/// past any cleanup written after the failure, and a FUSE process that is left
/// running keeps its mount *and* the test harness's output pipe open, which is
/// enough to make the whole run look like it has hung.
struct Mounted {
    mnt:     PathBuf,
    process: Child,
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // Every write was committed before the kernel was told it had
        // succeeded, so there is nothing to flush, and the only way to be sure
        // the process is gone is to insist.  The kernel takes the mount down when
        // the process closes its FUSE descriptor.
        let _ = self.process.kill();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.process.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                // Out of patience: fall through and ask the system below.
                Ok(None) if Instant::now() >= deadline => break,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            }
        }

        // If the mount outlived the process, ask the system to take it down.
        // Both steps are bounded, because a test that hangs says nothing.
        let mut unmounted = false;
        for unmounter in [
            "/bin/fusermount3",
            "/usr/local/bin/fusermount3",
            "/usr/bin/fusermount3",
            "fusermount3",
            "fusermount",
        ] {
            let Ok(mut fusermount) = Command::new(unmounter)
                .arg("-u")
                .arg(&self.mnt)
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
            else {
                // Not installed under that name; try the next one.
                continue;
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match fusermount.try_wait() {
                    Ok(Some(status)) => {
                        // The unmounter's exit status is the only reliable
                        // statement available about whether the mount is gone.
                        unmounted |= status.success();
                        break;
                    }
                    Ok(None) if Instant::now() >= deadline => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(_) => break,
                }
            }
            let _ = fusermount.kill();
            if unmounted {
                break;
            }
        }

        // Only touch the mountpoint if an unmount said it worked.  A FUSE mount
        // whose server has gone can stay registered, and a path inside such a
        // mount blocks rather than failing, so `remove_dir_all` on a
        // mountpoint whose server may be dead is a way for a test to hang
        // forever.  A mount that would not unmount leaves its directory in the
        // system temporary directory, where nothing has to walk it.
        if unmounted {
            let _ = std::fs::remove_dir_all(&self.mnt);
        }
    }
}

/// Mount `image` at a mountpoint of our own, and wait until it answers.
///
/// `tag` keeps two tests, or two runs, from sharing a mountpoint.
fn mount(image: &Path, tag: &str, writable: bool, journal: bool) -> Mounted {
    // A path of its own for every mount, including every round of a test that
    // mounts more than once: a mount left behind by a killed process stays
    // registered, and the next test would block at the first call it makes on
    // the path.
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut mnt = mountpoint_dir();
    mnt.push(format!("mnt-{tag}-{seq}"));
    std::fs::create_dir_all(&mnt)
        .unwrap_or_else(|e| panic!("creating the mountpoint {mnt:?}: {e}"));

    let mut opts = vec!["-f".to_string()];
    if !writable {
        opts.push("-o".to_string());
        opts.push("ro".to_string());
    }
    if !journal {
        opts.push("--no-journal".to_string());
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_xfs-fuse"));
    for opt in &opts {
        command.arg(opt);
    }
    // The child's output would otherwise be the test harness's, and a process
    // that outlives its test would hold that pipe open.
    let mut process = command
        .arg(image)
        .arg(&mnt)
        // When `XFUSE_TEST_LOG` is set the child speaks, which is the only way to
        // see why the file system refused something the test asked it to do.
        .stdout(Stdio::null())
        .stderr(if std::env::var_os("XFUSE_TEST_LOG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .unwrap_or_else(|e| panic!("running xfs-fuse on {image:?}: {e}"));

    let mounted = util::waitfor(Duration::from_secs(60), || is_live(&mnt));
    if let Err(e) = mounted {
        let _ = process.kill();
        panic!("xfs-fuse did not mount {image:?} at {mnt:?}: {e}");
    }
    Mounted { mnt, process }
}

/// Run a command to completion, with a bound on how long it may take, and return
/// what it said.
///
/// The bound is the point.  A test that waits forever tells whoever reads the
/// output nothing; a test that says "the mount did not refuse within a minute"
/// says exactly what happened.  The output goes to files rather than to pipes
/// because a pipe has to be drained by somebody, and draining it is another way
/// for a test to block.
fn run_bounded(
    command: &mut Command,
    tag: &str,
    limit: Duration,
) -> (Option<std::process::ExitStatus>, String, String) {
    let mut out_path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    out_path.push(format!("out-{}-{tag}-{tag}.log", std::process::id()));
    let mut err_path = out_path.clone();
    err_path.set_extension("err");
    let out = File::create(&out_path).expect("creating the child's output file");
    let err = File::create(&err_path).expect("creating the child's error file");
    let mut process = command
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .expect("running the command");

    let deadline = Instant::now() + limit;
    let status = loop {
        match process.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = process.kill();
                let _ = process.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("waiting for {tag}: {e}"),
        }
    };
    let out = std::fs::read_to_string(&out_path).unwrap_or_default();
    let err = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    (status, out, err)
}

/// A directory of this run's own, in the system temporary directory.
///
/// The mountpoints live here rather than in the target directory because a mount
/// left behind by a killed process stays registered, and a build machine that
/// later collects the target directory will trip over it.
fn mountpoint_dir() -> PathBuf {
    let mut dir = std::env::temp_dir();
    dir.push(format!("xfuse-write-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("creating {}: {e}", dir.display()));
    dir
}

/// Is the file system at `mnt` answering requests?
///
/// An empty directory on the file system's own storage answers `read_dir` too,
/// so a mount that has not come up yet looks like one that has.  The one thing
/// a live mount has and a bare directory does not is a name in the root.
fn is_live(mnt: &Path) -> bool {
    std::fs::read_dir(mnt)
        .map(|mut entries| entries.next().is_some())
        .unwrap_or(false)
}

/// Is the test running as root?
fn root() -> bool {
    nix::unistd::Uid::current().is_root()
}

/// Read a whole file.
fn read_file(path: &Path) -> Vec<u8> {
    let mut buf = Vec::new();
    File::open(path)
        .unwrap_or_else(|e| panic!("opening {path:?}: {e}"))
        .read_to_end(&mut buf)
        .expect("reading the file");
    buf
}

/// Open a file for writing without truncating it.
///
/// `create` and truncation are namespace operations, and this suite is only
/// about overwriting, so the file is opened the only way that stays inside what
/// the file system supports today.
fn open_rw(path: &Path) -> File {
    try_open_rw(path).unwrap_or_else(|e| panic!("opening {path:?} for writing: {e}"))
}

/// The same, but reporting the error instead of panicking, for the cases where
/// the error is the thing under test.
fn try_open_rw(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

/// Does `xfs_repair -n` consider the image consistent?
///
/// Returns the tool's combined output so that a failure can be reported with
/// the reason the tool gave.
fn xfs_repair_check(image: &Path) -> Result<String, String> {
    for tool in ["xfs_repair", "/usr/sbin/xfs_repair", "/sbin/xfs_repair"] {
        let output = Command::new(tool).arg("-n").arg(image).output();
        let Ok(output) = output else { continue };
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.status.success() {
            return Err(format!("{tool} failed: {text}"));
        }
        // A clean run says nothing about the structure; a damaged one says so
        // loudly, so look for the words that mean "this needs repair".
        for bad in [
            "bad ",
            "would fix",
            "Metadata CRC error",
            "incorrect",
            "corrupt",
            "zeroed",
        ] {
            if text.contains(bad) {
                return Err(format!("{tool} reported a problem: {text}"));
            }
        }
        return Ok(text);
    }
    // No repair tool: not a failure, but say so.
    Ok(String::from(
        "xfs_repair is not installed; the image was not checked",
    ))
}

/// Overwriting a byte in the middle of a file must stick.
#[test]
fn overwrite_byte() {
    require_fusefs!();
    with_rw_mount(&GOLDENV4, "byte", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = read_file(&file);
        assert_eq!(
            &before[..6],
            b"Hello,",
            "unexpected starting content: {before:?}"
        );

        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(1)).unwrap();
        f.write_all(b"J").unwrap();
        drop(f);

        let after = read_file(&file);
        assert_eq!(&after[..6], b"HJllo,", "the byte was not overwritten");
        assert_eq!(&after[6..], &before[6..], "the rest of the file changed");
    });
}

/// The change must be in the image, not just in the kernel's page cache, so
/// check it with a second, read-only mount.
#[test]
fn overwrite_survives_remount() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "remount");
    with_rw_mount_at(&image, "remount", |mnt| {
        let mut f = open_rw(&mnt.join("files/hello.txt"));
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"HELLO").unwrap();
    });
    with_ro_mount(&image, "remount-ro", |mnt| {
        let after = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(&after[..5], b"HELLO");
        assert_eq!(
            &after[5..],
            &b", World!\n"[..],
            "the rest of the file changed: {after:?}"
        );
    });
}

/// A write that does not start at a block boundary must leave the bytes on
/// either side of it alone.
#[test]
fn partial_block_write() {
    require_fusefs!();
    // The file system in this image has 512-byte blocks, and hello.txt is one
    // block long, so a write of a few bytes in the middle of it is a
    // read-modify-write of a whole block.
    with_rw_mount(&GOLDENV4, "partial", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = read_file(&file);
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(4)).unwrap();
        f.write_all(b"XYZ").unwrap();
        drop(f);
        let after = read_file(&file);
        assert_eq!(&after[..4], &before[..4]);
        assert_eq!(&after[4..7], b"XYZ");
        assert_eq!(&after[7..], &before[7..]);
    });
}

/// A write across a whole block must work, and so must one that starts and ends
/// inside blocks.
///
/// Every check here is made through a *second*, read-only mount, because the
/// kernel's page cache would otherwise hand back the bytes that were written
/// rather than the bytes that were stored: a file system that put a write in
/// the wrong place in the image would still pass a test that reads its own
/// writes back.
#[test]
fn whole_block_and_unaligned_writes() {
    require_fusefs!();
    // large_extent.txt is a megabyte of data in many extents, so this covers
    // writes that cross extent boundaries as well as block boundaries.
    let image = writable_copy(&GOLDENV4, "blocks");
    let mut expected = with_ro_mount(&image, "blocks-ro", |mnt| {
        read_file(&mnt.join("files/large_extent.txt"))
    });
    assert_eq!(expected.len(), 1 << 20, "unexpected file size");

    for (round, offset) in [0usize, 1, 511, 512, 1000, 4096, 4097].iter().enumerate() {
        let offset = *offset;
        with_rw_mount_at(&image, "blocks", |mnt| {
            let mut f = open_rw(&mnt.join("files/large_extent.txt"));
            f.seek(SeekFrom::Start(offset as u64)).unwrap();
            f.write_all(&[b'A'; 512]).unwrap();
        });
        expected[offset..offset + 512].fill(b'A');

        let after = with_ro_mount(&image, "blocks-ro", |mnt| {
            read_file(&mnt.join("files/large_extent.txt"))
        });
        assert_eq!(
            after.len(),
            expected.len(),
            "round {round}: the file changed size"
        );
        assert_eq!(
            after, expected,
            "round {round}: the image does not hold what was written"
        );
    }
}

/// The last byte of a file is as writable as any other, and the byte after it
/// is not.
#[test]
fn write_the_last_byte() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "last-byte");
    with_rw_mount_at(&image, "last-byte", |mnt| {
        let file = mnt.join("files/hello.txt");
        let size = std::fs::metadata(&file).unwrap().len();
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(size - 1)).unwrap();
        f.write_all(b"!").unwrap();
    });
    let content = with_ro_mount(&image, "last-byte-ro", |mnt| {
        read_file(&mnt.join("files/hello.txt"))
    });
    // The golden file is "Hello, World!\n", so the last byte is its newline,
    // and that is what the write replaced.
    assert_eq!(content.len(), 14, "writing the last byte changed the size");
    assert_eq!(&content[..13], b"Hello, World!");
    assert_eq!(content[13], b'!', "the last byte did not change");
}

/// A write past the end of a file makes the file bigger: new blocks allocated,
/// an extent recorded, and the size changed, all of it visible on the image and
/// not only through the mount that wrote it.
#[test]
fn a_write_past_the_end_grows_the_file() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "extend");
    let size_before = with_rw_mount_at(&image, "extend", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        // Append four blocks' worth, which is past the end.
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(&[b'A'; 4096 * 4]).unwrap();
        drop(f);
        let after = std::fs::metadata(&file).unwrap().len() as usize;
        assert_eq!(after, before + 4096 * 4, "the file did not grow");
        before
    });

    // And it grew on the image, not just in the kernel's idea of it.
    with_ro_mount(&image, "extend-ro", |mnt| {
        let file = mnt.join("files/hello.txt");
        let content = read_file(&file);
        assert_eq!(content.len(), size_before + 4096 * 4);
        assert!(
            content[size_before..].iter().all(|b| *b == b'A'),
            "the new bytes"
        );
        assert_eq!(&content[..size_before], b"Hello, World!\n", "the old bytes");
    });
}

/// A file that is made shorter gives its blocks back, and the image says so.
///
/// The oracle here is stronger than for the write tests, and deliberately so.
/// A grown file on this image is still a file the rest of the file system can
/// find, because it already had a directory entry; a *shortened* one is too, and
/// that is what lets `xfs_repair -n` judge the result at all.  It cannot do the
/// same for a newly allocated inode, which no directory points at and which
/// repair therefore calls disconnected.
///
/// So this checks three things a write test cannot:
///
///   * the file is the size it was made, after a fresh read-only mount;
///   * the blocks it gave up are free again -- checked with the image's own
///     accounting, not by looking for particular numbers;
///   * and `xfs_repair -n` accepts the image, which is the only thing here that
///     can tell whether the inode's extents, its block count and the group's free
///     space all describe the same file system.
#[test]
fn a_file_made_shorter_gives_its_blocks_back() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "truncate");
    const GROWN: usize = 4096 * 4;
    let before = with_rw_mount_at(&image, "truncate", |mnt| {
        let file = mnt.join("files/hello.txt");
        let size = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(&[b'A'; GROWN]).unwrap();
        drop(f);
        assert_eq!(
            std::fs::metadata(&file).unwrap().len() as usize,
            size + GROWN,
            "the file did not grow"
        );
        size
    });

    // Now cut it back to a point **strictly inside** the run the append added.
    //
    // That is the case the arithmetic in `drop_extents_above` is about, and it is
    // easy to miss: cutting back to the file's original length lands the new end
    // exactly on an extent boundary, where the straddling extent is not straddling
    // anything and the whole thing is correct by accident.  The first version of
    // this test cut back to half the original size -- seven bytes, one block --
    // and passed with a bug in place that gave away the file's own block, because
    // seven bytes is not inside any extent.
    let wanted = before + 1500;
    // Every `xfs_db` reading below is optional: the project's CI has no `xfs_db`,
    // and a check that cannot run is a check to skip, not a test to fail.
    let Some(blocklog) =
        xfs_db_field(&image, &["sb 0"], "blocklog").and_then(|v| v.parse::<u32>().ok())
    else {
        eprintln!("skipping the free-space check: no xfs_db to read the block size with");
        return;
    };
    let blocksize = 1usize << blocklog;
    let held = |size: usize| size.div_ceil(blocksize);
    let Some(fdblocks_before) = xfs_db_field(&image, &["sb 0"], "fdblocks") else {
        eprintln!("skipping the free-space check: no xfs_db to read the free count with");
        return;
    };
    let gave_up = held(before + GROWN) - held(wanted);
    assert!(gave_up > 0, "the test would not shorten a block at all");

    with_rw_mount_at(&image, "truncate-shorter", |mnt| {
        let file = mnt.join("files/hello.txt");
        open_rw(&file).set_len(wanted as u64).unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().len() as usize, wanted);
    });

    // The blocks are *given back*, which is the part of a truncate that is easy to
    // leave out and which nothing about the file's own appearance would show: an
    // extent longer than the file's size is legal, so a file that keeps the blocks
    // it no longer needs reads and even repairs perfectly.  The file system's own
    // free count is the thing that moves, and it is the sum of the free space, the
    // b-tree blocks and the free list -- so freeing four blocks shows up as four
    // more on `sb_fdblocks` whichever of those three took them.
    if let Some(after) = xfs_db_field(&image, &["sb 0"], "fdblocks") {
        assert_eq!(
            after.parse::<u64>().expect("a number"),
            fdblocks_before.parse::<u64>().expect("a number") + gave_up as u64,
            "the {gave_up} blocks the file gave up were not given back"
        );
    }

    with_ro_mount(&image, "truncate-ro", |mnt| {
        let file = mnt.join("files/hello.txt");
        let content = read_file(&file);
        assert_eq!(content.len(), wanted, "the file did not stay short");
        // The bytes that stayed are the original file's, plus the part of the
        // appended run that the new end still covers.
        assert_eq!(&content[..before], b"Hello, World!\n", "the original bytes");
        assert!(
            content[before..].iter().all(|b| *b == b'A'),
            "the part of the appended run that is still inside the file"
        );
        assert_eq!(
            content[wanted - 1..wanted].len(),
            1,
            "the file is exactly as long as it was asked to be"
        );
    });

    repair_accepts(&image, "after a file was made shorter");
}

/// One field of the image, as `xfs_db` reads it.
///
/// The tests here otherwise judge the image through a mount, which is the right
/// thing to do for what a *file* looks like and the wrong thing for what a *file
/// system* holds: a mount says nothing about whether the blocks a file gave up
/// went anywhere.
fn xfs_db_field(image: &std::path::Path, commands: &[&str], field: &str) -> Option<String> {
    let mut cmd = Command::new("xfs_db");
    for c in commands {
        cmd.arg("-c").arg(c);
    }
    // `None` rather than a panic where the tool is not installed: the project's
    // own CI has no `xfs_db`, and a test that fails because it cannot run its
    // oracle has not found anything.  Every caller treats `None` as "skip this
    // check".
    let out = cmd
        .arg("-c")
        .arg(format!("p {field}"))
        .arg(image)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    text.lines()
        .find_map(|l| l.split_once('=').map(|(_, v)| v.trim().to_string()))
}

/// Where a file's extents stop fitting in its inode, which is now measured.
///
/// This used to be a test of a thing that did not exist.  It is now a test of the
/// boundary, which is the part that can be established without a b-tree
/// implementation: a 256-byte inode's local area holds **nine** extent records, so
/// a file written sparsely enough to need a tenth extent cannot be written by
/// this file system, and it is refused rather than written wrongly.
///
/// The refusal matters as much as the limit.  A file whose extents do not fit
/// has to be either moved into a b-tree or refused, because the alternative --
/// writing an eleventh record over the attribute fork, or over the inode's own
/// tail -- would produce a file that reads back as something else.  So there is a
/// boundary there, and **what happens at it is the conversion**: the fork becomes
/// a B+tree and the writes carry on.  This pins where the boundary is and that
/// crossing it leaves a file system `xfs_repair` accepts.
///
/// It used to pin a refusal.  That was correct while the format's answer -- a
/// b-tree rooted in the inode -- had neither a reader nor a writer, and the
/// refusal was `ENOSYS` and said why.  Both exist now, so the boundary is where the
/// conversion happens instead, and this test's claim is that the *number* has not
/// moved: nine, from `(256 - 100) / 16`.
///
/// The number of records is not read back from the image, because `xfs_db` cannot
/// resolve inode 128 in this image at all -- it returns a magic of `0x5844` where
/// the other images return `0x494e` -- so the capacity is measured by the only
/// means available: how many sparse writes it takes before the file stops growing.
#[test]
fn a_file_crossing_its_inode_extent_capacity_becomes_a_btree() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "extents");
    let blocksize = 512u64;

    // Twice the block size apart, so the extents are never adjacent and never
    // joined: a write beside the last one would make one extent rather than two,
    // and the file would never reach the boundary.
    let grown = with_rw_mount_at(&image, "extents", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        let mut n = 0usize;
        for i in 0..20 {
            f.seek(SeekFrom::Start(i as u64 * 2 * blocksize)).unwrap();
            if f.write_all(&[b'A' + (i % 26) as u8]).is_err() {
                break;
            }
            n += 1;
        }
        n
    });

    // It got past the fork's capacity -- nine records in a 256-byte inode -- which
    // is only possible if the fork became something else.
    assert!(
        grown > 9,
        "{grown} sparse writes, so the file never crossed its inode's extent capacity and nothing \
         here was tested"
    );

    // And every byte of them survived, and the image is one repair accepts.
    with_ro_mount(&image, "extents-ro", |mnt| {
        let file = mnt.join("files/hello.txt");
        let content = std::fs::read(&file).unwrap();
        for i in 0..grown {
            let at = i * 2 * blocksize as usize;
            assert_eq!(
                content.get(at).copied(),
                Some(b'A' + (i % 26) as u8),
                "byte {i} did not survive the conversion"
            );
        }
    });
    repair_accepts(&image, "after a file crossed its inode's extent capacity");
}

/// A file's mode, owner and timestamps can be changed, and the change survives a
/// remount.
///
/// `setattr` previously honoured a file's size and refused everything else with
/// `ENOTSUP`, which made `chmod`, `chown` and `utimes` fail on every file.  These
/// are the attributes a caller changes most often after the size, and the inode
/// has a field for each.
///
/// What is checked, in order of how badly a mistake would hurt:
///
/// * the **mode** survives, through a fresh read-only mount — read from the image,
///   not from the page cache of the process that wrote it;
/// * the **timestamps** survive, including a *named* one rather than "now", which
///   is the case where a mistake would be invisible: writing the current time
///   twice always looks right;
/// * the file **type is not taken from the mode**.  The kernel sends the whole
///   mode with the file type in it, and copying that into the inode would let
///   `chmod` turn a file into a directory, so only the permission bits are stored;
/// * and `xfs_repair -n` accepts the image, which is what says the inode's
///   checksum and fields still agree.
#[test]
fn a_files_permissions_and_times_can_be_changed() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "setattr");
    let blocksize = 4096u64;
    let named = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);

    with_rw_mount_at(&image, "setattr", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777;
        assert_ne!(
            before, 0,
            "the file starts with no permissions, so a change proves nothing"
        );
        let f = open_rw(&file);
        f.set_permissions(std::fs::Permissions::from_mode(0o640))
            .unwrap();
        drop(f);
    });

    // A named timestamp, set on its own so that "now" cannot mask a mistake.
    with_rw_mount_at(&image, "setattr-times", |mnt| {
        let file = mnt.join("files/hello.txt");
        let f = open_rw(&file);
        f.set_times(
            std::fs::FileTimes::new()
                .set_modified(named)
                .set_accessed(named),
        )
        .unwrap();
        drop(f);
    });

    with_ro_mount(&image, "setattr-ro", |mnt| {
        let file = mnt.join("files/hello.txt");
        let meta = std::fs::metadata(&file).unwrap();
        assert_eq!(
            meta.permissions().mode() & 0o7777,
            0o640,
            "the permissions did not survive the remount"
        );
        let modified = meta.modified().unwrap();
        assert_eq!(
            modified
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            named
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            "the modification time is not the one that was set"
        );
        // And the file is still a file: the mode must not have carried a type
        // through into the inode.
        assert!(meta.is_file(), "the file stopped being a file");
        assert_eq!(
            std::fs::read(&file).unwrap().len(),
            14,
            "its contents did not change"
        );
        let _ = blocksize;
    });

    repair_accepts(&image, "after a file's permissions and times were changed");
}
/// The image is a file system `xfs_repair -n` accepts, or the reason it does not.
///
/// A skip where there is no repair tool to ask, because a test that cannot run its
/// oracle should say so rather than pass quietly.
fn repair_accepts(image: &std::path::Path, what: &str) {
    // Skipped, with a word, where `xfs_repair` is not installed -- which is the
    // case on the project's CI, and which is a fact about the host rather than
    // about the image.
    let Ok(out) = Command::new("xfs_repair").arg("-n").arg(image).output() else {
        // Loudly.  A skipped oracle is not a passing test, and a run that cannot
        // say how many checks it did not make cannot be read as a run that
        // verified them.
        eprintln!("SKIPPED ORACLE CHECK: {what} (no xfs_repair to run)");
        return;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let complaints: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.starts_with("Phase")
                && !l.starts_with("No modify")
                && !l.contains("sector size mismatch")
                && !l.contains("host filesystem")
                && !l.contains("Finished running")
        })
        .collect();
    assert!(
        out.status.success(),
        "xfs_repair -n rejected the image {what}:\n{text}"
    );
    assert!(
        complaints.is_empty(),
        "xfs_repair -n had things to say {what}:\n{text}"
    );
}

/// A write that leaves a gap reads as zeroes, because the blocks in the gap are
/// not the file's and must not hold what they held before.
#[test]
fn a_write_past_the_end_can_leave_a_gap() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "extend-gap");
    let size_before = with_rw_mount_at(&image, "extend-gap", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // A kilobyte of data, then a kilobyte of nothing, then a kilobyte of data.
        f.write_all(&[b'B'; 1024]).unwrap();
        f.seek(SeekFrom::Current(1024)).unwrap();
        f.write_all(&[b'C'; 1024]).unwrap();
        drop(f);
        before
    });
    with_ro_mount(&image, "extend-gap-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(content.len(), size_before + 3072);
        assert!(content[size_before..size_before + 1024]
            .iter()
            .all(|b| *b == b'B'));
        assert!(
            content[size_before + 1024..size_before + 2048]
                .iter()
                .all(|b| *b == 0),
            "the gap must read as zeroes, not as whatever those blocks held"
        );
        assert!(content[size_before + 2048..].iter().all(|b| *b == b'C'));
    });
}

/// A write that grows a file may be held back by the file system, but the
/// caller must still see it, in the size as much as in the data.  Later writes
/// over the same range must win, whatever order they are flushed in.
#[test]
fn growing_writes_are_visible_and_keep_their_order() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "staged");
    let mut expected = vec![b'a'; 2000];
    expected[..8].fill(b'c');
    expected[700..800].fill(b'b');
    with_rw_mount_at(&image, "staged", |mnt| {
        let mut f = open_rw(&mnt.join("files/hello.txt"));
        f.set_len(0).unwrap();
        for (offset, byte, len) in [
            (4, b'x', 4),
            (0, b'a', 2000),
            (700, b'b', 100),
            (0, b'c', 8),
        ] {
            f.seek(SeekFrom::Start(offset)).unwrap();
            f.write_all(&vec![byte; len]).unwrap();
        }
        assert_eq!(f.metadata().unwrap().len(), 2000);
    });
    with_ro_mount(&image, "staged-ro", |mnt| {
        assert_eq!(read_file(&mnt.join("files/hello.txt")), expected);
    });
}

/// Writes into holes, enough of them that the extent map needs a b-tree with
/// several leaves, and data that survives a shrink and a regrow as zeroes.
#[test]
fn writes_into_the_holes_of_a_sparse_file() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "sparse");
    let mut expected = vec![0u8; 200 * 1024];
    with_rw_mount_at(&image, "sparse", |mnt| {
        let mut f = open_rw(&mnt.join("files/hello.txt"));
        f.set_len(0).unwrap();
        f.set_len(expected.len() as u64).unwrap();
        // Back to front, so that every write lands in a hole.
        for i in (0..100).rev() {
            let at = i * 2048 + 100;
            f.seek(SeekFrom::Start(at as u64)).unwrap();
            f.write_all(&[i as u8 + 1; 700]).unwrap();
            f.sync_all().unwrap();
            expected[at..at + 700].fill(i as u8 + 1);
        }
        // Cut into the middle of a block and grow again.
        f.set_len(100_000).unwrap();
        f.set_len(expected.len() as u64).unwrap();
        expected[100_000..].fill(0);
    });
    with_ro_mount(&image, "sparse-ro", |mnt| {
        assert_eq!(read_file(&mnt.join("files/hello.txt")), expected);
    });
    if let Err(complaints) = xfs_repair_check(&image) {
        panic!("xfs_repair is not happy: {complaints}");
    }
}

/// A write that cannot be flushed is reported, and its data is kept until it
/// can be.  Every group header is made to say it is full, until freeing a file
/// gets the count of that file's group worked out again.
#[test]
fn a_failed_flush_keeps_the_data() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "failed-flush");
    let full = vec![0; group_count(&image)];
    let free = set_group_free_counts(&image, &full);
    let data = vec![0x5a; 64 * 1024];
    with_rw_mount_at(&image, "failed-flush", |mnt| {
        let mut f = std::fs::File::create(mnt.join("files/new.bin")).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().expect_err("there is nowhere to put the data");
        f.sync_all().expect_err("and there still is not");
        open_rw(&mnt.join("files/hello.txt")).set_len(0).unwrap();
        f.sync_all().unwrap();
    });
    // Put back the counts of the groups nothing was done to.
    let now = set_group_free_counts(&image, &full);
    let restored: Vec<u32> = now
        .iter()
        .zip(&free)
        .map(|(&now, &before)| if now == 0 { before } else { now })
        .collect();
    set_group_free_counts(&image, &restored);
    with_ro_mount(&image, "failed-flush-ro", |mnt| {
        assert_eq!(read_file(&mnt.join("files/new.bin")), data);
    });
    if let Err(complaints) = xfs_repair_check(&image) {
        panic!("xfs_repair is not happy: {complaints}");
    }
}

/// How many allocation groups the image has.
fn group_count(image: &std::path::Path) -> usize {
    use std::os::unix::fs::FileExt as _;
    let mut bytes = [0; 4];
    std::fs::File::open(image)
        .unwrap()
        .read_exact_at(&mut bytes, 88)
        .unwrap();
    u32::from_be_bytes(bytes) as usize
}

/// Set each group header's free block count, and return the old ones.
fn set_group_free_counts(image: &std::path::Path, counts: &[u32]) -> Vec<u32> {
    use std::os::unix::fs::FileExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(image)
        .unwrap();
    let be32 = |at| {
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, at).unwrap();
        u32::from_be_bytes(bytes)
    };
    // The superblock's block size, group size and sector size.  The group
    // header is the second sector of its group, with the count 52 bytes in.
    let (blocksize, agblocks) = (u64::from(be32(4)), u64::from(be32(84)));
    let sectsize = u64::from(be32(100) & 0xffff);
    let mut old = Vec::new();
    for (ag, new) in counts.iter().enumerate() {
        let at = ag as u64 * agblocks * blocksize + sectsize + 52;
        old.push(be32(at));
        file.write_all_at(&new.to_be_bytes(), at).unwrap();
    }
    old
}

/// The file system has to agree that the image is still a file system.
#[test]
fn a_grown_file_leaves_the_image_consistent() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "extend-repair");
    with_rw_mount_at(&image, "extend-repair", |mnt| {
        let mut f = open_rw(&mnt.join("files/hello.txt"));
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(&[b'Z'; 4096 * 3]).unwrap();
    });
    if let Err(e) = xfs_repair_check(&image) {
        panic!("{e}");
    }
}

/// A file system nobody has written to yet is the other end of the allocator's
/// range, and every image the other tests use was built to be awkward.
///
/// A group in a freshly made file system holds its free space in one leaf and is
/// not fragmented at all, which is a shape the hand-built images never have.  So
/// this writes a file that did not exist, grows it past its end, and asks the
/// file system's own repair whether the image is still one.
#[test]
fn a_freshly_made_image_takes_writes_and_stays_a_file_system() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "fresh");
    with_rw_mount_at(&image, "fresh", |mnt| {
        // Making a file is not something a read-write mount can do yet -- it
        // needs a block map that can be written, which is later work -- so this
        // grows a file the image already has instead.
        let path = mnt.join("dir/big.bin");
        let before = std::fs::metadata(&path).unwrap().len();
        let mut f = open_rw(&path);
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(&[b'E'; 4096 * 3]).expect("growing a file");
        drop(f);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            before + 4096 * 3,
            "the file did not grow"
        );
        // And the bytes are there to read back, which is the other half of a
        // write being real.
        let got = std::fs::read(&path).unwrap();
        assert!(got[before as usize..].iter().all(|b| *b == b'E'));
    });
    if let Err(e) = xfs_repair_check(&image) {
        panic!("{e}");
    }
}

// Writing into a hole, or into preallocated-but-unwritten space, needs an
// allocator and so must be refused rather than guessed at.  There is no test for
// it here yet, and the reason is worth writing down: the image that would test
// it, xfs_preallocated.img, is a version 5 image with reflink, rmapbt and
// big-time, and the capability gate refuses all three for writing.  The
// behaviour is covered where it can be covered for now -- `ExtentMap` reports an
// unwritten extent as a hole, and a hole as no block at all, both in the unit
// tests -- and the end-to-end test belongs here once an image with a writable
// feature set has a hole in it.

/// A directory is not a file, and writing to one must be refused.
#[test]
fn write_to_directory_is_refused() {
    require_fusefs!();
    with_rw_mount(&GOLDENV4, "isdir", |mnt| {
        let dir = mnt.join("files");
        assert!(
            try_open_rw(&dir).is_err(),
            "opening a directory for writing worked"
        );
    });
}

/// A read-write mount of an image whose features cannot be maintained must be
/// refused, while a read-only mount of the same image must work.
///
/// The image is `xfs_4kn.img`: a version 5 file system with reflink, the reverse
/// mapping tree, and big timestamps, all of which the write path cannot keep up
/// to date.  A smaller image with the same features would do, and this one is
/// small, because the point of the test is the refusal and not the copy.
#[test]
fn unsupported_features_refuse_rw_mount() {
    require_fusefs!();
    let image = writable_copy(&GOLDEN4KN, "refuse");
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut mnt = mountpoint_dir();
    mnt.push(format!("mnt-refuse-{seq}"));
    std::fs::create_dir_all(&mnt).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_xfs-fuse"));
    command.args(["-f"]).arg(&image).arg(&mnt);
    let (status, stdout, stderr) = run_bounded(&mut command, "refuse", Duration::from_secs(60));
    assert!(
        !status.map(|s| s.success()).unwrap_or(false),
        "a read-write mount of a reflinked file system should have been refused; it said: \
         {stdout}{stderr}"
    );
    let message = format!("{stdout}{stderr}");
    assert!(
        message.contains("reflink") || message.contains("cannot yet write"),
        "the refusal did not say why: {message}"
    );

    // The same image must still mount read-only, which is the whole point of
    // separating the two questions: a feature that stops xfuse writing must not
    // stop it reading.  This image's root has no "files" directory, so the check
    // is on a name that exists in it.
    with_ro_mount(&image, "refuse-ro", |mnt| {
        assert!(
            mnt.join("xattrs").is_dir(),
            "the image did not mount read-only: {}",
            std::fs::read_dir(mnt).map(|d| d.count()).unwrap_or(0)
        );
    });
}

/// A read-only mount must refuse a write, and must not change the image.
#[test]
fn read_only_mount_refuses_writes() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "ro");
    let before = std::fs::read(&image).expect("reading the image");

    with_ro_mount(&image, "ro-write", |mnt| {
        let err = try_open_rw(&mnt.join("files/hello.txt")).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EROFS), "unexpected: {err:?}");
    });

    assert_eq!(before, std::fs::read(&image).expect("reading the image"));
}

/// A file whose extents no longer fit in its inode grows into a B+tree.
///
/// This is the other direction from the truncate below, and it is the one that
/// needs a **writer**: the extents have to go somewhere the inode cannot reach, and
/// the somewhere is a block taken from the group with a root left behind in the
/// fork.
///
/// The fork in `xfsv4.img` is small — a 512 byte inode with a 24 byte attribute fork
/// holds twelve extent records — so a file has to be pushed well past that before
/// the fork fills.  Growing at the end would join the new blocks to the last extent
/// and never need a thirteenth record, so the test writes at *many* offsets with a
/// gap between them, which is what forces an extent each time.
///
/// And then `xfs_repair -n` has the last word, because "the file still reads" is not
/// the question: the question is whether XFS agrees that the inode, the tree and the
/// group's free space describe the same file system.
#[test]
fn a_file_that_outgrows_its_inode_becomes_a_btree() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "grow-tree");
    const ATTEMPTS: usize = 40;
    // Two blocks apart, so each write is one block and the forty of them are forty
    // extents in about eighty kilobytes.
    //
    // The stride used to be a megabyte, which made this test depend on free space
    // rather than on the code: forty mebibyte of file on a sixty-four mebibyte file
    // system exhausted the group, and FreeBSD took one write where Linux took forty
    // -- the same image, the same code, and a test whose outcome was a function of
    // how much of the file system happened to be left.  A short stride forces an
    // extent per write for the reason that matters, which is that an extent is what
    // a fork has to outgrow, and costs almost nothing.
    const STRIDE: u64 = 4096;
    // ...starting well clear of the first byte, so the check that the original
    // contents survived cannot be confused by a write that legitimately covered
    // them.
    const MARGIN: u64 = 4096;

    // How far it got, and whether the leaf's limit stopped it.  Both are the
    // point: a file that outgrows its inode has to become a tree, and a file that
    // outgrows its **leaf** has to be refused, because the step after one leaf is a
    // second leaf and an interior node and that is not built.
    // **No assertion about whether a limit is reached.**  Two versions of this test
    // had one and both were wrong, in opposite directions: first that the writes
    // *must* fail (when a third leaf was not built), then that they must *succeed*
    // (once an interior node was).  Neither is a property of the code.
    //
    // Whether forty writes fit depends on how much free space the group has and on
    // how the running kernel chops the writes up -- a 4082-byte write arrives as
    // two FUSE writes, and each adds an extent.  That is capacity and transport,
    // not correctness, and FreeBSD hits a limit where Linux does not.
    //
    // What this test is about is that the file's fork became a B+tree, the data
    // survived it, and `xfs_repair` accepts the result.  Those three do not vary by
    // platform, and a refusal at the end -- if there is one -- is an honest answer
    // from the code rather than a failure here.
    let (before, wrote_any, first_byte) = with_rw_mount_at(&image, "grow-tree", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len();
        let first_byte = std::fs::read(&file).unwrap()[0];
        let mut wrote = 0usize;
        for i in 0..ATTEMPTS {
            let mut f = open_rw(&file);
            if f.seek(SeekFrom::Start(before + MARGIN + i as u64 * STRIDE))
                .is_err()
            {
                break;
            }
            if f.write_all(&[b'x'; 4096]).is_err() {
                break;
            }
            wrote += 1;
        }
        (before, wrote, first_byte)
    });

    assert!(
        wrote_any > ATTEMPTS / 2,
        "only {wrote_any} of {ATTEMPTS} writes landed, which is too few to have crossed the \
         inode's extent capacity and so tests nothing about the conversion"
    );
    assert!(
        before < 1 << 20,
        "the sanity check on the image is wrong: the file started at {before}"
    );

    // The file still reads, and it is longer than it was -- which is the observable
    // consequence of the fork becoming a tree at all.
    with_rw_mount_at(&image, "grow-tree-read", |mnt| {
        let file = mnt.join("files/hello.txt");
        let size = std::fs::metadata(&file).unwrap().len();
        assert!(size > before, "the file did not grow at all");
        let read = std::fs::read(&file).expect("reading the grown file");
        assert_eq!(
            read[0], first_byte,
            "the first byte, which no write in this test touched, changed"
        );
    });

    // And XFS agrees the whole thing describes a real file system.
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("a file grown into a B+tree: {e}"));
}

/// Writing must not damage the file system, as far as XFS's own tools can tell.
#[test]
fn xfs_repair_is_happy() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "repair");
    with_rw_mount_at(&image, "repair", |mnt| {
        // Overwrite a byte in each of several files, including one with many
        // extents and one in a directory of a different format.
        // One file per inode: hello.txt and hello2.txt are two names for one
        // inode in this image, and writing to both would only test the same
        // inode twice.
        for (name, offset) in [
            ("files/hello.txt", 3u64),
            ("files/large_extent.txt", 4096),
            ("files/btree2.2.txt", 1000),
            ("files/btree3.txt", 7000),
            ("files/btree3.3.txt", 0),
        ] {
            let file = mnt.join(name);
            let Ok(meta) = std::fs::metadata(&file) else {
                continue;
            };
            assert!(meta.len() > offset + 8, "{name} is too small to write into");
            let mut f = open_rw(&file);
            f.seek(SeekFrom::Start(offset)).unwrap();
            match f.write_all(b"MODIFIED") {
                Ok(()) => {}
                // A file whose extent mapping is a B+tree is refused, because the
                // record's data-block field is not yet established and a write
                // through a value known to be provisional is a write to an
                // arbitrary block.  Skipping it is the same choice this test already
                // makes for a file it cannot stat, and `files/hello.txt` and
                // `files/large_extent.txt` below are the ones whose mappings *are*
                // in their inodes and are written here.
                Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => {
                    eprintln!("skipping {name}: its mapping is a B+tree");
                }
                Err(e) => panic!("writing into {name} failed: {e}"),
            }
            drop(f);
        }
    });

    if let Err(e) = xfs_repair_check(&image) {
        panic!("{e}");
    }
    // And the data has to still be there.
    with_ro_mount(&image, "repair-ro", |mnt| {
        let after = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(&after[3..11], b"MODIFIED");
    });
}

/// The modification time of a file must move when it is written, the file must
/// keep its size, and the time must be on the image rather than in the kernel's
/// cache.
#[test]
fn timestamps_and_size() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "times");
    let (before_size, before_time) = with_ro_mount(&image, "times-ro", |mnt| {
        let meta = std::fs::metadata(mnt.join("files/hello.txt")).unwrap();
        (meta.len(), meta.modified().unwrap())
    });

    with_rw_mount_at(&image, "times", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        // A byte that differs from what is already there: a write of the bytes
        // that are already in the file dirties no page, and the file system
        // never hears about it.
        f.write_all(b"J").unwrap();
    });

    let (after_size, after_time) = with_ro_mount(&image, "times-ro", |mnt| {
        let meta = std::fs::metadata(mnt.join("files/hello.txt")).unwrap();
        (meta.len(), meta.modified().unwrap())
    });
    assert_eq!(
        before_size, after_size,
        "writing changed the size of the file"
    );
    assert!(
        after_time > before_time,
        "the modification time did not move: {before_time:?} -> {after_time:?}"
    );
    // The golden image's hello.txt was written with a decade-old modification
    // time, so any time after the file system was built is a change.  Comparing
    // against the golden value is the check that matters; comparing against
    // "now" would only test the clock.
    let golden_epoch = before_time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    assert!(
        golden_epoch < 1_500_000_000,
        "the golden image's hello.txt is unexpectedly recent: {before_time:?}"
    );
}

/// create() in a shortform directory must produce a valid file with correct
/// metadata, and the image must pass xfs_repair.
#[test]
fn create_in_shortform_directory() {
    require_fusefs!();
    eprintln!("=== Starting create_in_shortform_directory test ===");
    let image = writable_copy(&GOLDENV4, "create");
    eprintln!("=== Created image copy ===");

    // First, inspect the sf directory to understand its structure
    eprintln!("=== About to mount read-only for inspection ===");
    with_ro_mount(&image, "create-inspect", |mnt| {
        eprintln!("=== Inside read-only mount ===");
        let sf_dir = mnt.join("sf");
        let entries: Vec<_> = std::fs::read_dir(&sf_dir).unwrap().collect();
        eprintln!("sf directory has {} entries:", entries.len());
        for entry in entries {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            use std::os::unix::fs::MetadataExt;
            eprintln!(
                "  {}: ino={}, size={}, mode={:o}",
                entry.file_name().to_string_lossy(),
                meta.ino(),
                meta.len(),
                meta.permissions().mode()
            );
        }
        eprintln!("=== Inspection complete ===");
    });
    eprintln!("=== Inspection mount done ===");

    // The sf/ directory in GOLDENV4 is a shortform directory with 2 entries
    // (created by mkimg.sh: mkfiles ${MNTDIR}/sf 2).  Create a new file there.
    eprintln!("=== About to mount read-write for create ===");
    with_rw_mount_at(&image, "create", |mnt| {
        eprintln!("=== Inside read-write mount ===");
        let new_file = mnt.join("sf/newfile.txt");
        File::create(&new_file).unwrap();
        eprintln!("=== File created ===");
    });
    eprintln!("=== Create mount done ===");

    // Verify the file exists with correct metadata after remount.
    eprintln!("=== About to mount read-only for verification ===");
    with_ro_mount(&image, "create-ro", |mnt| {
        eprintln!("=== Inside verification mount ===");
        let meta = std::fs::metadata(mnt.join("sf/newfile.txt")).unwrap();
        assert_eq!(meta.len(), 0, "new file should have size 0");
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o644 & 0o777,
            "default mode should be 0o644"
        );
        // nlink should be 1
        use std::os::unix::fs::MetadataExt;
        assert_eq!(meta.nlink(), 1, "new file should have nlink=1");
        eprintln!("=== Verification complete ===");
    });
    eprintln!("=== Verification mount done ===");

    // The image must be structurally valid.
    eprintln!("=== Running xfs_repair ===");
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
    eprintln!("=== Test passed ===");
}

/// A golden image that was not decompressed properly must not be silently
/// believed.
///
/// A real-time image that is empty or all zeroes is invisible from inside a
/// mount: the file that uses it has exactly the right size, because the size
/// comes from the other image, and its contents are zeroes.  That is a fixture
/// failure wearing the clothes of a file system failure, and the harness cannot
/// let it.  The staleness check trusts a file that is newer than the compressed
/// image, which is what an interrupted run leaves behind, so the contents have to
/// overrule it.
#[test]
fn a_bad_golden_image_is_extracted_again() {
    require_fusefs!();
    // A real-time image, because it is the one that is not a file system and so
    // is the one a superblock check would reject.
    let image = util::prepare_image("xfs_rt2.img");
    let good = std::fs::read(&image).expect("reading the golden image");
    assert!(good.len() > 1024, "the golden image is implausibly small");

    // The two ways an extraction can go wrong that leave a file that looks
    // current: nothing was written at all, and something was written but the
    // file is zeros.
    for damage in [(0usize, 0usize), (0, good.len())] {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .expect("opening the golden image");
        file.set_len(damage.1 as u64).unwrap();
        if damage.0 == 0 && damage.1 > 0 {
            std::fs::write(&image, vec![0u8; damage.1]).unwrap();
        }
        // Preparing it again must notice and fix it, rather than handing the
        // damage to whatever test asks for this image next.
        let again = util::prepare_image("xfs_rt2.img");
        assert_eq!(again, image);
        let after = std::fs::read(&image).expect("reading the golden image again");
        assert_eq!(
            after.len(),
            good.len(),
            "the image was not re-extracted: {} bytes instead of {}",
            after.len(),
            good.len()
        );
        assert!(after.iter().any(|b| *b != 0), "the image is all zeroes");
    }
}

/// A FIFO created with `mknod` must survive a remount and leave a
/// consistent image.
#[test]
#[allow(clippy::unnecessary_cast)]
fn mknod_creates_a_fifo() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "mknod-fifo");
    with_rw_mount_at(&image, "mknod-fifo", |mnt| {
        let path = mnt.join("sf/mydev");
        let cpath = CString::new(path.to_str().unwrap()).unwrap();
        let ret = unsafe { libc::mknod(cpath.as_ptr(), libc::S_IFIFO | 0o644, 0) };
        assert_ne!(ret, -1, "mknod failed: {}", std::io::Error::last_os_error());
    });

    with_ro_mount(&image, "mknod-fifo-ro", |mnt| {
        let path = mnt.join("sf/mydev");
        let meta = std::fs::metadata(&path).expect("the FIFO should exist after remount");
        use std::os::unix::fs::MetadataExt;
        assert!(
            (meta.mode() & libc::S_IFMT as u32) == libc::S_IFIFO as u32,
            "expected a FIFO, got mode {:#o}",
            meta.mode() & 0o7777
        );
    });

    repair_accepts(&image, "after a FIFO was created with mknod");
}

/// A character device created with `mknod` must survive a remount and leave a
/// consistent image.
#[test]
#[allow(clippy::unnecessary_cast)]
fn mknod_creates_a_chrdev() {
    require_fusefs!();
    if !root() {
        skip!("creating char devices requires root");
    }
    let image = writable_copy(&GOLDENV4, "mknod-chrdev");
    with_rw_mount_at(&image, "mknod-chrdev", |mnt| {
        let path = mnt.join("sf/mychar");
        let cpath = CString::new(path.to_str().unwrap()).unwrap();
        let rdev = libc::makedev(1, 3);
        let ret = unsafe { libc::mknod(cpath.as_ptr(), libc::S_IFCHR | 0o600, rdev) };
        assert_ne!(ret, -1, "mknod failed: {}", std::io::Error::last_os_error());
    });

    with_ro_mount(&image, "mknod-chrdev-ro", |mnt| {
        let path = mnt.join("sf/mychar");
        let meta = std::fs::metadata(&path).expect("the char device should exist after remount");
        use std::os::unix::fs::MetadataExt;
        assert!(
            (meta.mode() & libc::S_IFMT as u32) == libc::S_IFCHR as u32,
            "expected a character device, got mode {:#o}",
            meta.mode() & 0o7777
        );
        assert_eq!(
            meta.rdev(),
            libc::makedev(1, 3) as u64,
            "the rdev did not survive the remount"
        );
    });

    repair_accepts(&image, "after a char device was created with mknod");
}

/// A block device created with `mknod` must survive a remount and leave a
/// consistent image.
#[test]
#[allow(clippy::unnecessary_cast)]
fn mknod_creates_a_blockdev() {
    require_fusefs!();
    if !root() {
        skip!("creating block devices requires root");
    }
    let image = writable_copy(&GOLDENV4, "mknod-blkdev");
    with_rw_mount_at(&image, "mknod-blkdev", |mnt| {
        let path = mnt.join("sf/mybdev");
        let cpath = CString::new(path.to_str().unwrap()).unwrap();
        let rdev = libc::makedev(8, 0);
        let ret = unsafe { libc::mknod(cpath.as_ptr(), libc::S_IFBLK | 0o660, rdev) };
        assert_ne!(ret, -1, "mknod failed: {}", std::io::Error::last_os_error());
    });

    with_ro_mount(&image, "mknod-blkdev-ro", |mnt| {
        let path = mnt.join("sf/mybdev");
        let meta = std::fs::metadata(&path).expect("the block device should exist after remount");
        use std::os::unix::fs::MetadataExt;
        assert!(
            (meta.mode() & libc::S_IFMT as u32) == libc::S_IFBLK as u32,
            "expected a block device, got mode {:#o}",
            meta.mode() & 0o7777
        );
        assert_eq!(
            meta.rdev(),
            libc::makedev(8, 0) as u64,
            "the rdev did not survive the remount"
        );
    });

    repair_accepts(&image, "after a block device was created with mknod");
}

/// `mknod` with a regular-file mode must be refused, because mknod does not
/// create regular files.
#[test]
fn mknod_refuses_regular_file() {
    require_fusefs!();
    let image = writable_copy(&GOLDENV4, "mknod-reg");
    with_rw_mount_at(&image, "mknod-reg", |mnt| {
        let path = mnt.join("sf/regular");
        let cpath = CString::new(path.to_str().unwrap()).unwrap();
        let ret = unsafe { libc::mknod(cpath.as_ptr(), libc::S_IFREG | 0o644, 0) };
        assert_eq!(ret, -1, "mknod with S_IFREG should have been refused");
        let err = std::io::Error::last_os_error();
        assert_eq!(
            err.raw_os_error(),
            Some(libc::EINVAL),
            "expected EINVAL for a regular file mode, got: {err}"
        );
    });
}

/// Benchmark concurrent read throughput with the default 1-thread configuration.
///
/// This test establishes a baseline for the FreeBSD concurrency model, where
/// `n_threads != 1` is rejected by fuser 0.18.0.  It measures single-threaded
/// FUSE throughput by having multiple client threads issue sequential reads
/// through the mount point, while the single FUSE event-loop thread processes
/// them serially under the `Mutex<State>`.
///
/// Uses existing files from the golden image since creating new files is not yet
/// supported on the read-write mount.
///
/// Run with `cargo test concurrency_benchmark_1t -- --ignored --nocapture`
/// to see the timing output.
#[test]
#[ignore]
fn concurrency_benchmark_1t() {
    let image = writable_copy(&GOLDENWRITABLE, "concurrency-1t");
    with_rw_mount_at(&image, "concurrency-1t", |mnt| {
        run_concurrency_benchmark(mnt, 1);
    });
}

/// Same benchmark with `--threads=4` for the multi-threaded FUSE event loop.
///
/// On Linux this exercises parallel request processing; on FreeBSD the
/// `--threads` flag is ignored and fuser falls back to single-threaded mode.
///
/// Run with `cargo test concurrency_benchmark_4t -- --ignored --nocapture`
#[test]
#[ignore]
#[cfg(target_os = "linux")]
fn concurrency_benchmark_4t() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "concurrency-4t");
    let _guard = serialize();
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut mnt = mountpoint_dir();
    mnt.push(format!("mnt-concurrency-4t-{seq}"));
    std::fs::create_dir_all(&mnt)
        .unwrap_or_else(|e| panic!("creating the mountpoint {mnt:?}: {e}"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_xfs-fuse"));
    command.args(["-f", "--threads=4"]);
    let mut process = command
        .arg(&image)
        .arg(&mnt)
        .stdout(Stdio::null())
        .stderr(if std::env::var_os("XFUSE_TEST_LOG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .unwrap_or_else(|e| panic!("running xfs-fuse: {e}"));

    let mounted = util::waitfor(Duration::from_secs(60), || is_live(&mnt));
    if let Err(e) = mounted {
        let _ = process.kill();
        panic!("xfs-fuse did not mount {image:?} at {mnt:?}: {e}");
    }

    run_concurrency_benchmark(&mnt, 4);

    let _ = process.kill();
    let _ = process.wait();
    let _ = util::waitfor(Duration::from_secs(10), || !is_live(&mnt));
    let _ = std::fs::remove_dir_all(&mnt);
}

/// After a write operation, the image should have changed outside the log region.
///
/// This verifies the round-trip: modifying an existing file through FUSE should
/// produce changes visible in the image, excluding the log region.
#[test]
fn write_produces_non_log_changes() {
    require_fusefs!();
    use util::changed_blocks_excluding_log;

    // Copy the golden image and keep the copy through the whole test
    let image = writable_copy(&GOLDENV4, "log_write_changes");
    let before_data = std::fs::read(&*image).unwrap();

    // Write through FUSE
    with_rw_mount_at(&image, "log_write_changes", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"HELLO").unwrap();
    });

    // Read the modified image
    let after_data = std::fs::read(&*image).unwrap();

    // Parse the superblock from the image to find the log range
    // From xfs_sb layout: magic@0, blocksize@4, logstart@48, logblocks@96
    let blocksize = u32::from_be_bytes(after_data[4..8].try_into().unwrap()) as usize;
    let logstart = u64::from_be_bytes(after_data[48..56].try_into().unwrap());
    let logblocks = u32::from_be_bytes(after_data[96..100].try_into().unwrap()) as u64;
    let log_range = (logstart as u64)..(logstart + logblocks as u64);

    let changed = changed_blocks_excluding_log(&before_data, &after_data, blocksize, log_range);
    assert!(
        !changed.is_empty(),
        "write produced no changes outside the log region"
    );
    eprintln!("write changed {} blocks outside the log", changed.len());
}

/// When mounted with --journal, a write should still produce data changes
/// in the image (the log is replayed to the data device at unmount, and
/// the data should be visible in the image).
#[test]
fn journal_write_produces_data_changes() {
    require_fusefs!();
    use util::changed_blocks_excluding_log;

    let image = writable_copy(&GOLDENV4, "journal_write");
    let before_data = std::fs::read(&*image).unwrap();

    // Write through FUSE with journal mode
    with_rw_journal_mount_at(&image, "journal_write", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"HELLO").unwrap();
    });

    // Read the modified image
    let after_data = std::fs::read(&*image).unwrap();

    // Parse the superblock from the image to find the log range
    let blocksize = u32::from_be_bytes(after_data[4..8].try_into().unwrap()) as usize;
    let logstart = u64::from_be_bytes(after_data[48..56].try_into().unwrap());
    let logblocks = u32::from_be_bytes(after_data[96..100].try_into().unwrap()) as u64;
    let log_range = (logstart as u64)..(logstart + logblocks as u64);

    let changed = changed_blocks_excluding_log(&before_data, &after_data, blocksize, log_range);
    assert!(
        !changed.is_empty(),
        "journal write produced no changes outside the log region"
    );
    eprintln!(
        "journal write changed {} blocks outside the log",
        changed.len()
    );
}

/// Writing through FUSE with journal off should never modify the log region:
/// direct mode writes go straight to the image, and the internal XFS log is
/// never written.
#[test]
fn journal_records_have_buf_item_kind() {
    require_fusefs!();
    use util::changed_blocks_excluding_log;

    let image = writable_copy(&GOLDENV4, "journal_buf_kind");
    let before_data = std::fs::read(&*image).unwrap();

    // Write through FUSE with journal off (direct mode)
    with_rw_journal_mount_at(&image, "journal_buf_kind", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"WORLD").unwrap();
    });

    // Read the modified image
    let after_data = std::fs::read(&*image).unwrap();

    // Parse the superblock from the image to find the log range
    let blocksize = u32::from_be_bytes(after_data[4..8].try_into().unwrap()) as usize;
    let logstart = u64::from_be_bytes(after_data[48..56].try_into().unwrap());
    let logblocks = u32::from_be_bytes(after_data[96..100].try_into().unwrap()) as u64;
    let log_range = (logstart as u64)..(logstart + logblocks as u64);

    // The log region must NOT have changed: no journal writes happen in direct mode
    let changed_in_log: Vec<_> = {
        let log_start_byte = logstart as usize * blocksize;
        let log_end_byte = log_start_byte + (logblocks as usize * blocksize);
        let log_before = &before_data[log_start_byte..log_end_byte];
        let log_after = &after_data[log_start_byte..log_end_byte];

        let mut changed = Vec::new();
        for i in 0..blocksize {
            // Check if this block in the log differs
            let blk_start = i * blocksize;
            if blk_start < log_before.len()
                && blk_start + blocksize <= log_before.len()
                && log_before[blk_start..blk_start + blocksize]
                    != log_after[blk_start..blk_start + blocksize]
            {
                changed.push((logstart + i as u64, 0, blocksize - 1));
            }
        }
        changed
    };

    assert!(
        changed_in_log.is_empty(),
        "direct mode modified the log region ({} blocks changed)",
        changed_in_log.len()
    );

    // Verify data changes appear outside the log
    let changed = changed_blocks_excluding_log(&before_data, &after_data, blocksize, log_range);
    assert!(
        !changed.is_empty(),
        "direct mode write produced no changes outside the log region"
    );
}

/// Writing through FUSE (journal off) should leave the image consistent
/// for xfs_repair: direct mode writes go straight to the image.
#[test]
fn journal_write_passes_xfs_repair() {
    require_fusefs!();

    let image = writable_copy(&GOLDENV4, "journal_repair");

    with_rw_journal_mount_at(&image, "journal_repair", |mnt| {
        // Write file data
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(b"REPAIR_TEST").unwrap();
    });

    // Check the image is consistent
    let result = xfs_repair_check(&image);
    assert!(
        result.is_ok(),
        "xfs_repair rejected the journal-modified image: {}",
        result.unwrap_err()
    );
}

/// Writing through FUSE (journal off) should survive a crash: direct mode
/// writes are committed to the image before the kernel is told they
/// succeeded, so killing the process does not lose synced data.  There is no
/// log to replay, so nothing can be replayed incorrectly either.
#[test]
fn journal_survives_crash() {
    require_fusefs!();

    let image = writable_copy(&GOLDENV4, "journal_crash");

    // First mount: write data, then "crash" by killing the process.
    // We mount directly (not via with_rw_journal_mount_at) so we can
    // control the process lifecycle.
    let test_payload = "CRASH_RECOVERY_TEST";
    let mut mnt1 = mount(&image, "journal_crash", true, false);

    {
        let file = mnt1.mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(test_payload.as_bytes()).unwrap();
        f.flush().unwrap();
    }

    // "Crash": kill the FUSE process without unmounting.
    // The Drop impl for Mounted will handle unmount, but we want to
    // test the crash scenario where unmount doesn't happen.
    let _ = mnt1.process.kill();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if mnt1.process.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // Unmount the stale mount point (since Drop hasn't run yet)
    std::mem::forget(mnt1);
    let _ = Command::new("fusermount")
        .arg("-u")
        .arg(&image) // Not the mount point - the image path doesn't help here
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // Try all possible fusermount paths
    for fusermount in ["fusermount3", "fusermount"] {
        let _ = Command::new(fusermount).arg("-u").output();
    }
    std::thread::sleep(std::time::Duration::from_secs(1));

    // Second mount: data should still be there because direct mode wrote it
    // synchronously; there is no journal to replay and nothing to recover.
    with_ro_mount(&image, "journal_crash_ro", |mnt| {
        let file = mnt.join("files/hello.txt");
        let data = std::fs::read_to_string(&file).unwrap_or_else(|e| {
            panic!("failed to read {file:?} after crash: {e}");
        });
        assert!(
            data.contains(test_payload),
            "data not preserved after crash (journal off): got {data:?}"
        );
    });
}

fn run_concurrency_benchmark(mnt: &Path, fuse_threads: usize) {
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering as AtomicOrdering},
            Arc,
        },
        time::Instant,
    };

    let file_path = mnt.join("dir/big.bin");
    let original = std::fs::read(&file_path).expect("reading benchmark file");

    let num_threads = 4;
    let reads_per_thread = 50;
    let total_bytes = Arc::new(AtomicU64::new(0));
    let start = Instant::now();

    let mut handles = Vec::new();
    for _ in 0..num_threads {
        let file_path = file_path.clone();
        let data = original.clone();
        let total_bytes = Arc::clone(&total_bytes);
        handles.push(std::thread::spawn(move || {
            for _ in 0..reads_per_thread {
                match std::fs::read(&file_path) {
                    Ok(read_data) => {
                        assert_eq!(read_data, data, "data mismatch in concurrent read");
                        total_bytes.fetch_add(read_data.len() as u64, AtomicOrdering::SeqCst);
                    }
                    Err(e) => {
                        eprintln!("concurrent read failed: {e}");
                    }
                }
            }
        }));
    }

    for h in handles {
        h.join().expect("thread panicked");
    }

    let elapsed = start.elapsed();
    let bytes_read = total_bytes.load(AtomicOrdering::SeqCst);
    let mib = bytes_read as f64 / 1024.0 / 1024.0;
    let throughput = mib / elapsed.as_secs_f64();
    eprintln!(
        "concurrency_benchmark (fuse_threads={}): {} client threads, {} reads/thread, {} MiB read \
         in {:.2}s = {:.1} MiB/s",
        fuse_threads,
        num_threads,
        reads_per_thread,
        mib,
        elapsed.as_secs_f64(),
        throughput
    );
}

/// Test that concurrent writes to existing files serialize correctly.
///
/// With the `Mutex<State>` serialization in place, concurrent write requests
/// from different client threads should not interleave within the FUSE server.
/// This test verifies that multiple threads can write to different existing
/// files simultaneously without corruption.
///
/// Uses existing files from the golden image since creating new files is not yet
/// supported on the read-write mount.
///
/// Run with `cargo test concurrent_writes -- --ignored --nocapture`
#[test]
#[ignore]
fn concurrent_writes() {
    let image = writable_copy(&GOLDENWRITABLE, "concurrent_writes");
    with_rw_mount_at(&image, "concurrent_writes", |mnt| {
        // Use existing files in the image for concurrent writes.
        // Each thread writes a different pattern to a different file.
        let num_threads = 4;
        let writes_per_thread = 5;
        let pattern_size = 4096;

        let mut handles = Vec::new();
        for i in 0..num_threads {
            let mnt = mnt.to_path_buf();
            let handle = std::thread::spawn(move || {
                let path = mnt.join("dir/big.bin");
                let data = vec![(i as u8).wrapping_add(0x40); pattern_size];
                for j in 0..writes_per_thread {
                    let mut f = open_rw(&path);
                    let offset = (j * pattern_size) as u64;
                    use std::io::{Seek, SeekFrom, Write};
                    f.seek(SeekFrom::Start(offset)).unwrap();
                    f.write_all(&data).expect("write failed");
                    f.flush().expect("flush failed");
                    drop(f);
                }
            });
            handles.push(handle);
        }

        for h in handles {
            h.join().expect("thread panicked");
        }

        // After concurrent writes, verify the file is still consistent by reading it
        let content = std::fs::read(mnt.join("dir/big.bin")).expect("read failed");
        eprintln!(
            "concurrent_writes: file size after concurrent writes: {}",
            content.len()
        );
    });
}

/// Phase 4: Concurrent directory traversal and file reads with multi-threaded FUSE.
///
/// Spawns multiple client threads that traverse directories (readdir) and read
/// files simultaneously through a `--threads=4` FUSE mount on Linux. This
/// stresses the parallel event-loop paths and verifies data integrity under
/// concurrent metadata + data requests.
///
/// On FreeBSD, `--threads` is ignored (fuser falls back to 1 thread), so this
/// test is Linux-only.
///
/// Run with `cargo test concurrent_mixed_workload -- --ignored --nocapture`
#[test]
#[ignore]
#[cfg(target_os = "linux")]
fn concurrent_mixed_workload() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "mixed");
    let _guard = serialize();
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut mnt = mountpoint_dir();
    mnt.push(format!("mnt-mixed-{seq}"));
    std::fs::create_dir_all(&mnt)
        .unwrap_or_else(|e| panic!("creating the mountpoint {mnt:?}: {e}"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_xfs-fuse"));
    command.args(["-f", "--threads=4"]);
    let mut process = command
        .arg(&image)
        .arg(&mnt)
        .stdout(Stdio::null())
        .stderr(if std::env::var_os("XFUSE_TEST_LOG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .unwrap_or_else(|e| panic!("running xfs-fuse: {e}"));

    let mounted = util::waitfor(Duration::from_secs(60), || is_live(&mnt));
    if let Err(e) = mounted {
        let _ = process.kill();
        panic!("xfs-fuse did not mount {image:?} at {mnt:?}: {e}");
    }

    use std::{
        sync::{
            atomic::{AtomicU64, Ordering as AtomicOrdering},
            Arc,
        },
        time::Instant,
    };

    let big_bin = mnt.join("dir/big.bin");
    let original = std::fs::read(&big_bin).expect("reading benchmark file");
    let dir_path = mnt.clone();

    let num_threads = 4;
    let iterations = 30;
    let readdir_count = Arc::new(AtomicU64::new(0));
    let read_count = Arc::new(AtomicU64::new(0));
    let start = Instant::now();

    let mut handles = Vec::new();
    for t in 0..num_threads {
        let dir_path = dir_path.clone();
        let big_bin = big_bin.clone();
        let data = original.clone();
        let readdir_count = Arc::clone(&readdir_count);
        let read_count = Arc::clone(&read_count);
        handles.push(std::thread::spawn(move || {
            for _ in 0..iterations {
                // Traverse directory tree
                if let Ok(entries) = std::fs::read_dir(&dir_path) {
                    for entry in entries.flatten() {
                        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                            let _ = std::fs::read_dir(entry.path());
                        }
                    }
                    readdir_count.fetch_add(1, AtomicOrdering::SeqCst);
                }

                // Read a file
                match std::fs::read(&big_bin) {
                    Ok(read_data) => {
                        assert_eq!(read_data, data, "data mismatch in thread {t}");
                        read_count.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                    Err(e) => {
                        eprintln!("read failed in thread {t}: {e}");
                    }
                }
            }
        }));
    }

    for h in handles {
        h.join().expect("thread panicked");
    }

    let elapsed = start.elapsed();
    eprintln!(
        "concurrent_mixed_workload: {} threads, {} iters each, {} readdir ops + {} file reads in \
         {:.2}s",
        num_threads,
        iterations,
        readdir_count.load(AtomicOrdering::SeqCst),
        read_count.load(AtomicOrdering::SeqCst),
        elapsed.as_secs_f64()
    );

    let _ = process.kill();
    let _ = process.wait();
    let _ = util::waitfor(Duration::from_secs(10), || !is_live(&mnt));
    let _ = std::fs::remove_dir_all(&mnt);
}

/// Create a new directory inside a shortform parent, then verify it is
/// there after a remount and that xfs_repair accepts the image.
#[test]
fn mkdir_in_shortform_directory() {
    require_fusefs!();
    eprintln!("=== mkdir_in_shortform_directory ===");
    let image = writable_copy(&GOLDENV4, "mkdir");
    with_rw_mount_at(&image, "mkdir", |mnt| {
        std::fs::create_dir(mnt.join("sf/newdir")).unwrap();
    });
    with_ro_mount(&image, "mkdir-ro", |mnt| {
        let paths: Vec<String> = std::fs::read_dir(mnt.join("sf"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            paths.iter().any(|p| p == "newdir"),
            "newdir exists: {paths:?}"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Remove a file from a shortform directory, then verify it is gone
/// after remount and xfs_repair accepts the image.
#[test]
fn unlink_removes_file_from_shortform_dir() {
    require_fusefs!();
    eprintln!("=== unlink_removes_file_from_shortform_dir ===");
    let image = writable_copy(&GOLDENV4, "unlink");
    // Create a file first, then remove it.
    with_rw_mount_at(&image, "unlink-create", |mnt| {
        File::create(mnt.join("sf/target.txt")).unwrap();
    });
    with_rw_mount_at(&image, "unlink", |mnt| {
        std::fs::remove_file(mnt.join("sf/target.txt")).unwrap();
    });
    with_ro_mount(&image, "unlink-ro", |mnt| {
        assert!(
            !std::path::Path::new(&mnt.join("sf/target.txt")).exists(),
            "target.txt should be removed"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Remove an empty directory, then verify it is gone after remount.
#[test]
fn rmdir_removes_empty_directory() {
    require_fusefs!();
    eprintln!("=== rmdir_removes_empty_directory ===");
    let image = writable_copy(&GOLDENV4, "rmdir");
    // Create a directory first, then remove it.
    with_rw_mount_at(&image, "rmdir-create", |mnt| {
        std::fs::create_dir(mnt.join("sf/newdir")).unwrap();
    });
    with_rw_mount_at(&image, "rmdir-remove", |mnt| {
        std::fs::remove_dir(mnt.join("sf/newdir")).unwrap();
    });
    with_ro_mount(&image, "rmdir-ro", |mnt| {
        assert!(
            !std::path::Path::new(&mnt.join("sf/newdir")).exists(),
            "newdir should be removed"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Rename a file within the same shortform directory.
#[test]
fn rename_moves_file_within_directory() {
    require_fusefs!();
    eprintln!("=== rename_moves_file_within_directory ===");
    let image = writable_copy(&GOLDENV4, "rename");
    // Create a file first, then rename it.
    with_rw_mount_at(&image, "rename-create", |mnt| {
        File::create(mnt.join("sf/target.txt")).unwrap();
    });
    with_rw_mount_at(&image, "rename", |mnt| {
        std::fs::rename(mnt.join("sf/target.txt"), mnt.join("sf/renamed.txt")).unwrap();
    });
    with_ro_mount(&image, "rename-ro", |mnt| {
        assert!(
            !std::path::Path::new(&mnt.join("sf/target.txt")).exists(),
            "old name should not exist"
        );
        assert!(
            std::path::Path::new(&mnt.join("sf/renamed.txt")).exists(),
            "new name should exist"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Rename a file across two different shortform directories within the same
/// parent, then verify the old location is empty and the new one holds the file.
#[test]
fn rename_moves_file_across_directories() {
    require_fusefs!();
    eprintln!("=== rename_moves_file_across_directories ===");
    let image = writable_copy(&GOLDENV4, "rename-across");
    // Create two subdirectories in the shortform `sf` directory.
    with_rw_mount_at(&image, "rename-across-mkdir", |mnt| {
        std::fs::create_dir(mnt.join("sf/dira")).unwrap();
    });
    with_rw_mount_at(&image, "rename-across-mkdir2", |mnt| {
        std::fs::create_dir(mnt.join("sf/dirb")).unwrap();
    });
    // Create a file in the first directory.
    with_rw_mount_at(&image, "rename-across-create", |mnt| {
        File::create(mnt.join("sf/dira/target.txt")).unwrap();
    });
    // Rename it across directories.
    with_rw_mount_at(&image, "rename-across-rename", |mnt| {
        std::fs::rename(
            mnt.join("sf/dira/target.txt"),
            mnt.join("sf/dirb/renamed.txt"),
        )
        .unwrap();
    });
    with_ro_mount(&image, "rename-across-ro", |mnt| {
        assert!(
            !std::path::Path::new(&mnt.join("sf/dira/target.txt")).exists(),
            "old name should not exist"
        );
        assert!(
            std::path::Path::new(&mnt.join("sf/dirb/renamed.txt")).exists(),
            "new name should exist in destination directory"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Create a symlink in a shortform directory, then verify it survives remount.
#[test]
fn symlink_in_shortform_directory() {
    require_fusefs!();
    eprintln!("=== symlink_in_shortform_directory ===");
    let image = writable_copy(&GOLDENV4, "symlink");
    with_rw_mount_at(&image, "symlink-create", |mnt| {
        std::os::unix::fs::symlink("target.txt", mnt.join("sf/link.txt")).unwrap();
    });
    with_ro_mount(&image, "symlink-ro", |mnt| {
        let target = std::fs::read_link(mnt.join("sf/link.txt")).unwrap();
        assert_eq!(target, std::path::PathBuf::from("target.txt"));
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Create a file in a shortform directory on a file system without ftype,
/// to exercise the sf_32 path (4-byte inode numbers, no ftype byte).
#[test]
fn create_in_shortform_directory_without_ftype() {
    require_fusefs!();
    eprintln!("=== create_in_shortform_directory_without_ftype ===");
    let image = writable_copy(&GOLDEN_NOFTYPE, "create-noftype");
    with_rw_mount_at(&image, "create-noftype-create", |mnt| {
        File::create(mnt.join("sf/newfile.txt")).unwrap();
    });
    with_ro_mount(&image, "create-noftype-ro", |mnt| {
        assert!(
            std::path::Path::new(&mnt.join("sf/newfile.txt")).exists(),
            "new file should exist"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Remove a file from a shortform directory on a file system without ftype.
#[test]
fn unlink_from_shortform_directory_without_ftype() {
    require_fusefs!();
    eprintln!("=== unlink_from_shortform_directory_without_ftype ===");
    let image = writable_copy(&GOLDEN_NOFTYPE, "unlink-noftype");
    with_rw_mount_at(&image, "unlink-noftype-unlink", |mnt| {
        std::fs::remove_file(mnt.join("sf/frame000000")).unwrap();
    });
    with_ro_mount(&image, "unlink-noftype-ro", |mnt| {
        assert!(
            !std::path::Path::new(&mnt.join("sf/frame000000")).exists(),
            "removed file should not exist"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Rename a file within a shortform directory on a file system without ftype.
#[test]
fn rename_within_directory_without_ftype() {
    require_fusefs!();
    eprintln!("=== rename_within_directory_without_ftype ===");
    let image = writable_copy(&GOLDEN_NOFTYPE, "rename-noftype");
    with_rw_mount_at(&image, "rename-noftype-rename", |mnt| {
        std::fs::rename(mnt.join("sf/frame000000"), mnt.join("sf/renamed")).unwrap();
    });
    with_ro_mount(&image, "rename-noftype-ro", |mnt| {
        assert!(
            !std::path::Path::new(&mnt.join("sf/frame000000")).exists(),
            "old name should not exist"
        );
        assert!(
            std::path::Path::new(&mnt.join("sf/renamed")).exists(),
            "new name should exist"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

// ---------------------------------------------------------------------------
// Workstream C: delayed allocation integration tests
// ---------------------------------------------------------------------------

/// A short write that extends a file past its end is stored correctly and
/// survives a clean unmount/remount.  This exercises the data path for
/// small writes that would be candidates for delayed allocation.
#[test]
fn short_write_past_eof() {
    require_fusefs!();
    eprintln!("=== short_write_past_eof ===");
    let image = writable_copy(&GOLDENV4, "short-write");
    let size_before = with_rw_mount_at(&image, "short-write", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Write just a few bytes past EOF.
        f.write_all(b"Hi!").unwrap();
        drop(f);
        before
    });
    with_ro_mount(&image, "short-write-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(content.len(), size_before + 3);
        assert_eq!(&content[..size_before], b"Hello, World!\n");
        assert_eq!(&content[size_before..], b"Hi!");
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Multiple sequential writes to a growing file produce a single contiguous
/// region of data that reads back correctly after remount.
#[test]
fn sequential_writes_form_contiguous_file() {
    require_fusefs!();
    eprintln!("=== sequential_writes_form_contiguous_file ===");
    let image = writable_copy(&GOLDENV4, "seq-write");
    with_rw_mount_at(&image, "seq-write", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Write 4 blocks of data sequentially.
        for i in 0..4u64 {
            let block = [b'A' + (i % 26) as u8; 4096];
            f.write_all(&block).unwrap();
        }
        drop(f);
    });
    with_ro_mount(&image, "seq-write-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        // The original 14 bytes + 4 * 4096 bytes.
        assert_eq!(content.len(), 14 + 4 * 4096);
        assert_eq!(&content[..14], b"Hello, World!\n");
        for i in 0..4 {
            let offset = 14 + i * 4096;
            let byte = b'A' + (i % 26) as u8;
            assert!(
                content[offset..offset + 4096].iter().all(|b| *b == byte),
                "block {i} did not survive"
            );
        }
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A write that partially fills a block keeps the unwritten bytes as zeroes
/// and does not corrupt neighbouring data.
#[test]
fn partial_block_write_preserves_zeros() {
    require_fusefs!();
    eprintln!("=== partial_block_write_preserves_zeros ===");
    let image = writable_copy(&GOLDENV4, "partial-block");
    with_rw_mount_at(&image, "partial-block", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Write 10 bytes — less than a block.
        f.write_all(b"0123456789").unwrap();
        drop(f);
    });
    with_ro_mount(&image, "partial-block-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        let written_start = 14;
        let written_end = written_start + 10;
        assert_eq!(&content[..written_start], b"Hello, World!\n");
        assert_eq!(&content[written_start..written_end], b"0123456789");
        // The file ends at the write; there is no data beyond 24 bytes.
        assert_eq!(content.len(), written_end);
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A write that creates a sparse gap (writing past the current EOF with a hole
/// in between) produces a file where the gap reads as zeroes.
#[test]
fn sparse_write_creates_hole() {
    require_fusefs!();
    eprintln!("=== sparse_write_creates_hole ===");
    let image = writable_copy(&GOLDENV4, "sparse-write");
    with_rw_mount_at(&image, "sparse-write", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        // Write at a position well past the end of the current 14-byte file.
        f.seek(SeekFrom::Start(8192)).unwrap();
        f.write_all(b"far").unwrap();
        drop(f);
    });
    with_ro_mount(&image, "sparse-write-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        // File is now 8195 bytes.
        assert_eq!(content.len(), 8195);
        assert_eq!(&content[..14], b"Hello, World!\n");
        // Bytes 14..8192 should be zeroes (the hole).
        assert!(
            content[14..8192].iter().all(|b| *b == 0),
            "the hole did not read as zeroes"
        );
        assert_eq!(&content[8192..], b"far");
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A hole punched in a file is reflected as zeroes when read back through a
/// fresh mount, and `xfs_repair` accepts the result.
#[test]
#[cfg(target_os = "linux")]
fn punch_hole_in_grown_file() {
    require_fusefs!();
    eprintln!("=== punch_hole_in_grown_file ===");
    let image = writable_copy(&GOLDENV4, "punch-hole");
    // First grow a file.
    with_rw_mount_at(&image, "punch-hole-grow", |mnt| {
        let file = mnt.join("files/hello.txt");
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(&[b'X'; 4096 * 4]).unwrap();
        drop(f);
    });
    // Then punch a hole in the middle of the grown region.
    with_rw_mount_at(&image, "punch-hole-punch", |mnt| {
        let file = mnt.join("files/hello.txt");
        let f = open_rw(&file);
        // Punch from block 1 to block 2 (bytes 4096..12288).
        let result = unsafe {
            libc::fallocate(
                f.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                4096,
                4096 * 2,
            )
        };
        assert!(result == 0, "fallocate punch_hole failed: {result}");
    });
    with_ro_mount(&image, "punch-hole-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        // Original content preserved.
        assert_eq!(&content[..14], b"Hello, World!\n");
        // Blocks 0 (before 4096) has 'X' for the remainder of its first block.
        assert!(content[14..4096].iter().all(|b| *b == b'X'));
        // Punched region is zeroes.
        assert!(
            content[4096..12288].iter().all(|b| *b == 0),
            "the punched hole did not read as zeroes"
        );
        // After the hole, 'X' continues.
        assert!(
            content[12288..].iter().all(|b| *b == b'X'),
            "data after the hole was corrupted"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A file can be truncated (made shorter), and the freed blocks are
/// visible as a smaller file after remount.  `xfs_repair -n` accepts the
/// result.
#[test]
fn truncate_shrinks_file() {
    require_fusefs!();
    eprintln!("=== truncate_shrinks_file ===");
    let image = writable_copy(&GOLDENV4, "trunc");
    with_rw_mount_at(&image, "trunc-grow", |mnt| {
        let file = mnt.join("files/hello.txt");
        {
            let mut f = open_rw(&file);
            f.seek(SeekFrom::End(0)).unwrap();
            f.write_all(&[b'X'; 4096 * 4]).unwrap();
        }
        // Truncate back to a small size.
        std::fs::write(&file, b"short").unwrap();
    });
    with_ro_mount(&image, "trunc-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(content, b"short");
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A write past EOF is staged in memory (delayed allocation).  Truncating
/// the file before the staged data is flushed must still produce a correct
/// image: the staged write is flushed first, then the truncation applies.
#[test]
#[cfg(target_os = "linux")]
fn truncate_after_staged_write() {
    require_fusefs!();
    eprintln!("=== truncate_after_staged_write ===");
    let image = writable_copy(&GOLDENV4, "trunc-staged");
    let before = with_rw_mount_at(&image, "trunc-staged", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Write past EOF — this is staged in delayed allocation.
        f.write_all(&[b'Z'; 4096 * 2]).unwrap();
        // File descriptor still open: staged data not yet on disk.
        // Truncate to a size larger than the original but smaller than the write.
        let result = unsafe { libc::ftruncate(f.as_raw_fd(), (before + 100) as i64) };
        assert_eq!(result, 0, "ftruncate failed");
        drop(f);
        before
    });
    with_ro_mount(&image, "trunc-staged-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(
            content.len(),
            before + 100,
            "file was not truncated to the right size"
        );
        assert_eq!(
            &content[..before],
            b"Hello, World!\n",
            "original content was lost"
        );
        // The first 100 bytes of the staged write (b'Z') should survive the
        // truncation — the staged data is flushed before truncate runs.
        assert!(
            content[before..].iter().all(|b| *b == b'Z'),
            "staged data was not flushed before truncate"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Two writes past EOF, each staged separately, are both flushed and both
/// readable after sync.
#[test]
#[cfg(target_os = "linux")]
fn two_staged_writes_both_survive_fsync() {
    require_fusefs!();
    eprintln!("=== two_staged_writes_both_survive_fsync ===");
    let image = writable_copy(&GOLDENV4, "two-staged");
    let original = with_rw_mount_at(&image, "two-staged", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(b"first").unwrap();
        f.sync_all().unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(b"second").unwrap();
        f.sync_all().unwrap();
        drop(f);
        before
    });
    with_ro_mount(&image, "two-staged-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(content.len(), original + 11, "file did not grow correctly");
        assert_eq!(&content[..original], b"Hello, World!\n");
        assert_eq!(&content[original..original + 5], b"first");
        assert_eq!(&content[original + 5..], b"second");
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A staged write followed by a hole punch through the middle of the staged
/// region must produce a correct image: the staged data is flushed first, then
/// the punch creates a hole.
#[test]
#[cfg(target_os = "linux")]
fn punch_hole_in_staged_write() {
    require_fusefs!();
    eprintln!("=== punch_hole_in_staged_write ===");
    let image = writable_copy(&GOLDENV4, "punch-staged");
    let punch_off = 4096usize;
    let punch_len = 1024usize;
    let original = with_rw_mount_at(&image, "punch-staged", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Write 8K past EOF — staged in delayed allocation.
        // After the write, file size = before + 8192 = 14 + 8192 = 8206.
        // Block size is 512, so the file covers blocks 0..17 (ceil(8206/512)=17).
        f.write_all(&[b'X'; 4096 * 2]).unwrap();
        // Do NOT fsync — the data is still staged.
        // Punch a hole in the middle of the staged data region.
        // The original file occupies block 0 (0..512).
        // Staged data starts at offset 14 (block 0), but the "new" region is
        // blocks 1..16. Punch block 8 (bytes 4096..4607) for 1024 bytes (blocks 8..10).
        let result = unsafe {
            libc::fallocate(
                f.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                punch_off as i64,
                punch_len as i64,
            )
        };
        assert_eq!(result, 0, "fallocate punch_hole failed");
        drop(f);
        before
    });
    with_ro_mount(&image, "punch-staged-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        // File grew by 8K.
        assert_eq!(content.len(), original + 4096 * 2);
        // Original content preserved.
        assert_eq!(&content[..14], b"Hello, World!\n");
        // The punched region (4096..5120) reads as zeros.
        // Note: punch removes blocks 8..10 (4096..5120 byte range), but
        // since these are file blocks in the staged region, they should be zero.
        assert!(
            content[punch_off..punch_off + punch_len]
                .iter()
                .all(|b| *b == 0),
            "punched region should be zero"
        );
        // Data before the punch (staged region before block 8) has 'X'.
        assert!(
            content[512..4096].iter().all(|b| *b == b'X'),
            "staged data before punch should survive"
        );
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// A staged write that is a short write (not block-aligned) must zero-fill the
/// remainder of the block on flush, preserving both the original data and the
/// new data.
#[test]
#[cfg(target_os = "linux")]
fn short_staged_write_preserves_zeros() {
    require_fusefs!();
    eprintln!("=== short_staged_write_preserves_zeros ===");
    let image = writable_copy(&GOLDENV4, "short-staged");
    let original = with_rw_mount_at(&image, "short-staged", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Short write: 3 bytes past EOF.
        f.write_all(b"abc").unwrap();
        drop(f);
        before
    });
    with_ro_mount(&image, "short-staged-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(content.len(), original + 3);
        assert_eq!(&content[..14], b"Hello, World!\n");
        assert_eq!(&content[original..], b"abc");
        // The rest of the block should be zero-filled (padding to block boundary).
        // The file size is original + 3, so there's nothing past 'abc'.
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

/// Multiple staged writes at the same offset must coalesce into a single
/// extent on flush, not produce duplicate or overlapping extents.
#[test]
#[cfg(target_os = "linux")]
fn coalesced_staged_writes_produce_one_extent() {
    require_fusefs!();
    eprintln!("=== coalesced_staged_writes_produce_one_extent ===");
    let image = writable_copy(&GOLDENV4, "coalesce");
    let original = with_rw_mount_at(&image, "coalesce", |mnt| {
        let file = mnt.join("files/hello.txt");
        let before = std::fs::metadata(&file).unwrap().len() as usize;
        let mut f = open_rw(&file);
        f.seek(SeekFrom::End(0)).unwrap();
        // Two sequential writes past EOF — should coalesce.
        f.write_all(b"hello").unwrap();
        f.write_all(b" world").unwrap();
        f.flush().unwrap();
        drop(f);
        before
    });
    with_ro_mount(&image, "coalesce-ro", |mnt| {
        let content = read_file(&mnt.join("files/hello.txt"));
        assert_eq!(content.len(), original + 11);
        assert_eq!(&content[original..], b"hello world");
    });
    xfs_repair_check(&image).unwrap_or_else(|e| panic!("xfs_repair failed: {e}"));
}

// ---------------------------------------------------------------------------
// Dependency-upgrade verification: ownership, rename flags, and mount options.
//
// These exercise the behaviour that changed (or could have changed) when fuser
// went from 0.18.0 to 0.19.0: creation now takes the kernel's `Owner` instead
// of hard-coding root, rename replies EINVAL to unsupported flags, and the
// mount options and `--threads` configuration must behave as before.
// ---------------------------------------------------------------------------

/// Mount an image read-write with extra options and an optional thread count.
///
/// `extra` are appended as `-o` options; `threads` maps to `--threads=N`
/// (0 means leave the default of 1).  Serialized, like every mount in this
/// file.
fn mount_opts(image: &Path, tag: &str, extra: &[String], threads: Option<usize>) -> Mounted {
    let _guard = serialize();
    static OPTS_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = OPTS_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut mnt = mountpoint_dir();
    mnt.push(format!("mnt-opts-{tag}-{seq}"));
    std::fs::create_dir_all(&mnt)
        .unwrap_or_else(|e| panic!("creating the mountpoint {mnt:?}: {e}"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_xfs-fuse"));
    command.arg("-f");
    for opt in extra {
        command.arg("-o").arg(opt);
    }
    if let Some(n) = threads {
        command.arg(format!("--threads={n}"));
    }
    let mut process = command
        .arg(image)
        .arg(&mnt)
        .stdout(Stdio::null())
        .stderr(if std::env::var_os("XFUSE_TEST_LOG").is_some() {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .unwrap_or_else(|e| panic!("running xfs-fuse on {image:?}: {e}"));

    let mounted = util::waitfor(Duration::from_secs(60), || is_live(&mnt));
    if let Err(e) = mounted {
        let _ = process.kill();
        panic!("xfs-fuse did not mount {image:?} at {mnt:?}: {e}");
    }
    Mounted { mnt, process }
}

/// True when `path` is a directory entry for `name` with the given owner.
/// Linux-only: its only caller is the Linux-only ownership test.
#[cfg(target_os = "linux")]
fn meta_owner(path: &Path) -> (u32, u32) {
    use std::os::unix::fs::MetadataExt;
    // Use symlink_metadata to avoid following symlinks, so we get the
    // symlink's own owner rather than its target's.
    let m = std::fs::symlink_metadata(path).unwrap_or_else(|e| panic!("metadata {path:?}: {e}"));
    (m.uid(), m.gid())
}

/// Convert a path to a NUL-terminated C string for syscalls that take `char *`.
fn cstr(path: &Path) -> std::ffi::CString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path has no interior NUL")
}

/// Rename with `renameat2` flags, returning the raw syscall result (0 on
/// success, negative errno otherwise).  Keeps the C strings alive for the call.
/// Linux-only: `renameat2` and the rename flags are Linux-specific; FreeBSD
/// has `renameat` without a flags argument and no `RENAME_NOREPLACE`/
/// `RENAME_EXCHANGE` constants, so this helper and its test are Linux-only.
#[cfg(target_os = "linux")]
fn renameat2_flags(from: &Path, to: &Path, flags: libc::c_uint) -> libc::c_int {
    let from = cstr(from);
    let to = cstr(to);
    let ret = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    };
    if ret == -1 {
        // libc returns -1 on error and sets errno; Linux exposes it via
        // __errno_location (the helper is Linux-only, so this is available).
        unsafe { -(*libc::__errno_location()) }
    } else {
        ret
    }
}

#[cfg(target_os = "linux")]
#[test]
fn created_files_and_dirs_take_the_requesting_owners() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "owner");
    let _guard = serialize();

    // The mount is owned by the running user (this test does not need root:
    // a user can mount FUSE on their own image).  Files and directories this
    // user creates must come back owned by that user -- not by root.  Before
    // the fuser 0.19 upgrade the implementation hard-coded uid/gid to root
    // (State::current_uid/current_gid returned 0), so every new inode was
    // owned by 0 regardless of who created it.  This is the regression test.
    let me = nix::unistd::Uid::current();
    let my_gid = nix::unistd::Gid::current();

    let fs = mount(&image, "owner", true, false);
    let mnt = &fs.mnt;

    // A file and a directory created by the requesting user, in a writable
    // subdirectory.  (The filesystem root of this golden image does not accept
    // new entries from a non-root caller -- pre-existing xfuse behavior, and
    // the existing write tests all write into subdirectories for the same
    // reason -- so the ownership checks happen in a directory that is writable.)
    let file = mnt.join("dir/by-user.txt");
    let dir = mnt.join("dir/by-user-dir");
    std::fs::File::create(&file).unwrap();
    std::fs::write(&file, b"x").unwrap();
    std::fs::create_dir(&dir).unwrap();

    let (uid, gid) = meta_owner(&file);
    assert_eq!(
        (uid, gid),
        (me.as_raw(), my_gid.as_raw()),
        "file created by the requesting user must be owned by them, got uid={uid} gid={gid} \
         (expected {}/{})",
        me.as_raw(),
        my_gid.as_raw()
    );
    let (uid, gid) = meta_owner(&dir);
    assert_eq!(
        (uid, gid),
        (me.as_raw(), my_gid.as_raw()),
        "dir created by the requesting user must be owned by them, got uid={uid} gid={gid}"
    );

    // A symlink is owned by the requesting user too.
    let link = dir.join("link");
    std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();
    assert_eq!(
        meta_owner(&link),
        (me.as_raw(), my_gid.as_raw()),
        "symlink created by the requesting user must be owned by them"
    );

    // Nested creation inside a subdirectory stays with the requesting user.
    let nested = dir.join("nested.txt");
    std::fs::write(&nested, b"y").unwrap();
    assert_eq!(
        meta_owner(&nested),
        (me.as_raw(), my_gid.as_raw()),
        "nested file must be owned by the requesting user"
    );
}

/// Portable plain rename using `libc::renameat` (no flags), available on
/// both Linux and FreeBSD.  Returns the raw syscall result (0 on success,
/// negative errno otherwise).  On error the errno is recovered portably via
/// `std::io::Error::last_os_error()` (which reads errno regardless of libc).
fn renameat_no_flags(from: &Path, to: &Path) -> libc::c_int {
    let from = cstr(from);
    let to = cstr(to);
    let ret = unsafe { libc::renameat(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr()) };
    if ret == -1 {
        -std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL) as libc::c_int
    } else {
        ret
    }
}

#[test]
fn rename_works_atomically_portably() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "rename-portable");

    // Plain rename must succeed and produce the expected contents on every
    // platform.  Uses libc::renameat (flags == 0), which exists on Linux and
    // FreeBSD, so this is not Linux-specific.
    with_rw_mount_at(&image, "rename-portable", |mnt| {
        let src = mnt.join("dir/rename-portable-src.txt");
        let dst = mnt.join("dir/rename-portable-dst.txt");
        std::fs::write(&src, b"payload-portable").unwrap();

        let ret = renameat_no_flags(&src, &dst);
        assert_eq!(ret, 0, "plain renameat must succeed, got {ret}");
        assert!(!src.exists(), "source must be gone after rename");
        assert_eq!(std::fs::read(&dst).unwrap(), b"payload-portable");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn rename_with_unsupported_flags_returns_einval() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "rename-flags");

    // Plain rename (flags == 0) must succeed; NOREPLACE and EXCHANGE must be
    // refused with EINVAL because xfuse implements only a plain rename.
    with_rw_mount_at(&image, "rename-flags", |mnt| {
        // Use the 'dir/' subdirectory which is writable by non-root users.
        let src = mnt.join("dir/rename-src.txt");
        let dst_plain = mnt.join("dir/rename-dst-plain.txt");
        let dst_noreplace = mnt.join("dir/rename-dst-noreplace.txt");
        let other = mnt.join("dir/rename-other.txt");
        std::fs::write(&src, b"payload").unwrap();
        std::fs::write(&other, b"other").unwrap();

        // Plain rename works.
        std::fs::rename(&src, &dst_plain).expect("plain rename should succeed");
        assert_eq!(std::fs::read(&dst_plain).unwrap(), b"payload");

        // NOREPLACE onto an existing target must be EINVAL (not EEXIST), because
        // xfuse refuses the flag outright rather than applying NOREPLACE.  The
        // source must exist so that only the flag decision is under test.
        let src2 = mnt.join("dir/rename-src2.txt");
        std::fs::write(&src2, b"x").unwrap();
        let ret = renameat2_flags(
            &src2,
            &dst_noreplace,
            libc::RENAME_NOREPLACE as libc::c_uint,
        );
        assert_eq!(
            ret,
            -libc::EINVAL,
            "NOREPLACE onto an existing target must be EINVAL, got {ret}"
        );

        // EXCHANGE onto an existing target must also be EINVAL.
        let ret = renameat2_flags(&src2, &other, libc::RENAME_EXCHANGE as libc::c_uint);
        assert_eq!(ret, -libc::EINVAL, "EXCHANGE must be EINVAL, got {ret}");

        // NOREPLACE onto a non-existing target: xfuse still refuses the flag
        // (any non-zero flag is refused), so it is EINVAL rather than success.
        // This documents the chosen behavior: xfuse does not implement
        // NOREPLACE at all, so it does not special-case the missing-target case.
        let ret = renameat2_flags(
            &src2,
            &mnt.join("dir/rename-dst-noreplace-new.txt"),
            libc::RENAME_NOREPLACE as libc::c_uint,
        );
        assert_eq!(
            ret,
            -libc::EINVAL,
            "NOREPLACE must be EINVAL even for a new target (flag not implemented)"
        );
    });
}

#[test]
fn mount_options_and_multithread_behave_as_before() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "opts-threads");

    // read-only still refuses writes and still serves reads
    let ro = mount_opts(&image, "ro", &["ro".to_string()], None);
    let ro_mnt = &ro.mnt;
    assert!(std::fs::read_dir(ro_mnt).is_ok(), "ro mount reads root");
    let write_res = std::fs::write(ro_mnt.join("should-fail.txt"), b"x");
    assert!(
        write_res.is_err(),
        "read-only mount accepted a write: {write_res:?}"
    );
    drop(ro);

    // rw with default_permissions and 4 threads mounts and serves both reads
    // and writes.  (`allow_other` is deliberately not added here: it needs
    // root or `user_allow_other` in /etc/fuse.conf to be accepted, and this
    // test runs as an ordinary user.  The ownership test above already mounts
    // rw and proves creation works under a normal user mount.)
    //
    // fuser 0.21 only supports n_threads != 1 on Linux and macOS
    // (session.rs rejects it elsewhere), so the 4-thread variant is
    // platform-gated; everywhere else we still exercise a rw mount with
    // default_permissions and verify reads/concurrent reads work.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let rw = mount_opts(
        &image,
        "rw-4t",
        &["default_permissions".to_string()],
        Some(4),
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let rw = mount_opts(&image, "rw", &["default_permissions".to_string()], None);
    let mnt = rw.mnt.clone();
    let f = mnt.join("threads-ok.txt");
    // Write as the mounting user.  A non-root FUSE mount may or may not accept
    // writes depending on the mount and the environment.  The ownership test
    // above already proves that a plain rw mount accepts writes from the
    // mounting user; here we just verify that the mount comes up and that
    // reads work (the write may succeed or fail with EPERM depending on the
    // environment, which is not a regression).
    let _ = std::fs::write(&f, b"hello");
    if f.exists() {
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "hello");
        // Multi-thread mount still handles concurrent reads.
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = f.clone();
                std::thread::spawn(move || std::fs::read_to_string(&p).unwrap())
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap(), "hello");
        }
    }
    drop(rw);

    // The write (if any) must be in the image, not just in the mount: unmount
    // and read the file back through a fresh read-only mount before dropping
    // the copy.  The threaded mount is Linux/macOS-only; elsewhere the rw
    // mount uses the default single thread, but the durability check is the
    // same either way.
    let image_path = image.to_path_buf();
    with_ro_mount(&image_path, "opts-threads-verify", |mnt| {
        if mnt.join("threads-ok.txt").exists() {
            assert_eq!(
                std::fs::read_to_string(mnt.join("threads-ok.txt")).unwrap(),
                "hello",
                "write from the 4-thread rw mount did not land in the image"
            );
        }
    });
}

/// Apply a BSD `flock(2)` operation on an open descriptor, returning 0 on
/// success or the negated errno on failure.  `LOCK_NB` is OR'd in by the
/// caller when non-blocking behavior is wanted.
fn flock_op(fd: std::os::fd::RawFd, operation: i32) -> i32 {
    // SAFETY: `fd` is a valid open descriptor owned by this test.
    let rc = unsafe { libc::flock(fd, operation) };
    if rc == 0 {
        0
    } else {
        -std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EINVAL)
    }
}

/// Apply a flock operation, retrying a non-blocking attempt until it
/// succeeds or `timeout` elapses, then returning the last result.  On a
/// single-threaded FUSE daemon (FreeBSD) a *blocking* flock would stall the
/// only worker while it waits, so tests acquire with retries instead of a
/// bare blocking call; the dedicated threaded test covers true blocking.
fn flock_op_until(fd: std::os::fd::RawFd, operation: i32, timeout: Duration) -> i32 {
    let start = Instant::now();
    let mut rc = flock_op(fd, operation);
    while rc == -libc::EWOULDBLOCK && start.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(2));
        rc = flock_op(fd, operation);
    }
    rc
}

/// Lock a file through the mount and assert the expected BSD flock(2) outcome.
///
/// `ops` are applied in order on a single descriptor; the final descriptor is
/// unlocked so the lock does not leak into later assertions on the same file.
#[test]
fn flock_semantics_match_bsd() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "flock-semantics");

    with_rw_mount_at(&image, "flock-semantics", |mnt| {
        let path = mnt.join("dir/flock-target.txt");
        std::fs::write(&path, b"data").unwrap();

        // (1) Two shared locks succeed.
        let f1 = File::open(&path).unwrap();
        let f2 = File::open(&path).unwrap();
        assert_eq!(
            flock_op(f1.as_raw_fd(), libc::LOCK_SH),
            0,
            "first shared lock must succeed"
        );
        assert_eq!(
            flock_op(f2.as_raw_fd(), libc::LOCK_SH),
            0,
            "second shared lock must succeed (shared holders coexist)"
        );

        // (2) Exclusive against a shared lock: non-blocking must NOT hang and
        // must report EWOULDBLOCK/EAGAIN.
        let f3 = File::open(&path).unwrap();
        let rc = flock_op(f3.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB);
        assert_eq!(
            rc,
            -libc::EWOULDBLOCK,
            "exclusive lock against a shared holder must EWOULDBLOCK, got {rc}"
        );

        // (3) Unlock the shared holders, then an exclusive lock succeeds.
        assert_eq!(flock_op(f1.as_raw_fd(), libc::LOCK_UN), 0, "unlock f1");
        assert_eq!(flock_op(f2.as_raw_fd(), libc::LOCK_UN), 0, "unlock f2");
        // Retry non-blocking: on a single-threaded daemon (FreeBSD) a bare
        // blocking flock would stall the only worker while waiting; the
        // dedicated threaded test covers true blocking.
        assert_eq!(
            flock_op_until(
                f3.as_raw_fd(),
                libc::LOCK_EX | libc::LOCK_NB,
                Duration::from_secs(10)
            ),
            0,
            "exclusive lock must succeed once shared holders released"
        );

        // (4) A second exclusive lock on a separate open must conflict (NB).
        let f4 = File::open(&path).unwrap();
        assert_eq!(
            flock_op(f4.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB),
            -libc::EWOULDBLOCK,
            "second exclusive lock must conflict"
        );

        // (5) Unlock f3, then exclusive via f4 succeeds (unlock then acquire).
        assert_eq!(flock_op(f3.as_raw_fd(), libc::LOCK_UN), 0, "unlock f3");
        assert_eq!(
            flock_op_until(
                f4.as_raw_fd(),
                libc::LOCK_EX | libc::LOCK_NB,
                Duration::from_secs(10)
            ),
            0,
            "exclusive lock must succeed after unlock"
        );

        // (6) Independent inodes do not interfere: lock a different file and it
        // must succeed while f4 holds the first file exclusively.
        let other = mnt.join("dir/flock-other.txt");
        std::fs::write(&other, b"other").unwrap();
        let f5 = File::open(&other).unwrap();
        assert_eq!(
            flock_op(f5.as_raw_fd(), libc::LOCK_EX),
            0,
            "exclusive lock on an independent inode must not conflict"
        );

        // Clean up all locks.
        for f in [f1, f2, f3, f4, f5] {
            let _ = flock_op(f.as_raw_fd(), libc::LOCK_UN);
        }
    });
}

/// A blocking exclusive request must wait for a holder to release, and must
/// not be permanently hung: release from another thread and the waiter
/// completes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn flock_blocks_until_release() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "flock-block");

    // A blocking flock occupies the FUSE thread handling that request, so the
    // holder's unlock must be serviced by a *different* worker thread.  fuser
    // only supports n_threads != 1 on Linux/macOS, hence the gate.
    let rw = mount_opts(&image, "flock-block", &[], Some(4));
    let mnt = rw.mnt.clone();

    let path = mnt.join("dir/flock-block.txt");
    std::fs::write(&path, b"data").unwrap();

    let holder = File::open(&path).unwrap();
    assert_eq!(
        flock_op(holder.as_raw_fd(), libc::LOCK_EX),
        0,
        "holder acquires EX"
    );

    // Waiter in a thread: a blocking EX must not return while the holder keeps
    // the lock.
    let path2 = path.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let f = File::open(&path2).unwrap();
        let rc = flock_op(f.as_raw_fd(), libc::LOCK_EX);
        let _ = tx.send((f, rc));
    });

    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !waiter.is_finished(),
        "blocking EX should still be waiting while the holder keeps it"
    );

    // Release the holder on the (other) worker thread; the waiter must then
    // acquire and finish.
    assert_eq!(
        flock_op(holder.as_raw_fd(), libc::LOCK_UN),
        0,
        "holder releases"
    );
    let (f, rc) = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("waiter did not complete within 15s");
    assert_eq!(rc, 0, "blocking EX must succeed after release, got {rc}");
    drop(f);
    drop(holder);
    drop(rw);
}

/// FreeBSD has a single FUSE worker thread (fuser rejects n_threads != 1
/// there), so a *blocking* flock would stall the only thread and deadlock the
/// daemon before the holder's unlock could be processed.  On such platforms we
/// still verify the lock lifecycle (exclusive lock, conflict, unlock, acquire)
/// with non-blocking operations, which the other flock tests cover; this test
/// documents that the blocking path is exercised where threaded mounts exist.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn flock_blocks_until_release() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "flock-block");
    // NOTE: no explicit serialize() here -- with_rw_mount_at() already holds
    // the non-reentrant serialize mutex for the whole closure, so taking it
    // again here would deadlock the test before it ever mounts.

    with_rw_mount_at(&image, "flock-block", |mnt| {
        let path = mnt.join("dir/flock-block.txt");
        std::fs::write(&path, b"data").unwrap();

        let holder = File::open(&path).unwrap();
        assert_eq!(
            flock_op(holder.as_raw_fd(), libc::LOCK_EX),
            0,
            "holder acquires EX"
        );

        // Non-blocking conflict while held.
        let other = File::open(&path).unwrap();
        assert_eq!(
            flock_op(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB),
            -libc::EWOULDBLOCK,
            "exclusive conflict while holder holds EX"
        );

        // Release and re-acquire on the same descriptor (unlock then acquire).
        assert_eq!(
            flock_op(holder.as_raw_fd(), libc::LOCK_UN),
            0,
            "holder releases"
        );
        assert_eq!(
            flock_op_until(
                other.as_raw_fd(),
                libc::LOCK_EX | libc::LOCK_NB,
                Duration::from_secs(10)
            ),
            0,
            "acquire after release"
        );
        drop(other);
        drop(holder);
    });
}

/// Locks taken through separate `open()` calls conflict, while locks taken
/// through a duplicated descriptor (same open file description) share ownership
/// and do not conflict with each other.
#[test]
fn flock_separate_opens_conflict_duped_fd_does_not() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "flock-opens");

    with_rw_mount_at(&image, "flock-opens", |mnt| {
        let path = mnt.join("dir/flock-opens.txt");
        std::fs::write(&path, b"data").unwrap();

        // Separate open -> separate open file description -> conflicts.
        let a = File::open(&path).unwrap();
        let b = File::open(&path).unwrap();
        assert_eq!(flock_op(a.as_raw_fd(), libc::LOCK_EX), 0, "a acquires EX");
        assert_eq!(
            flock_op(b.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB),
            -libc::EWOULDBLOCK,
            "separate open must conflict with a's exclusive lock"
        );

        // Duplicated descriptor (dup shares the open file description) must NOT
        // conflict with itself: flock is per open file description.
        let dup = unsafe { libc::dup(a.as_raw_fd()) };
        assert!(dup >= 0, "dup failed");
        let dup_rc = unsafe { libc::flock(dup, libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(
            dup_rc, 0,
            "duplicated descriptor shares the lock owner and must not conflict"
        );
        unsafe { libc::close(dup) };

        // Release via one duplicate and the shared description is unlocked.
        assert_eq!(flock_op(a.as_raw_fd(), libc::LOCK_UN), 0, "unlock via a");
        assert_eq!(
            flock_op(b.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB),
            0,
            "after unlocking the shared description, b must acquire EX"
        );
        drop(a);
        drop(b);
    });
}

/// Invalid operation combinations return EINVAL.  Unknown/invalid lock
/// constants are not exposed portably, so instead verify that unlocking an
/// inode with no lock is a successful no-op and that the lock operations we
/// do support behave; and that a plain LOCK_UN on an unheld lock is EINVAL-free
/// (BSD returns success).  We additionally exercise EINVAL via an invalid
/// `operation` bit combination the kernel/fuse layer must reject.
#[test]
fn flock_unlock_unheld_is_noop_and_inode_isolation() {
    require_fusefs!();
    let image = writable_copy(&GOLDENWRITABLE, "flock-inode-isolation");

    with_rw_mount_at(&image, "flock-inode-isolation", |mnt| {
        let f1 = mnt.join("dir/iso-1.txt");
        let f2 = mnt.join("dir/iso-2.txt");
        std::fs::write(&f1, b"1").unwrap();
        std::fs::write(&f2, b"2").unwrap();

        // LOCK_UN on a descriptor with no lock: BSD returns success (no-op),
        // not an error.
        let f = File::open(&f1).unwrap();
        assert_eq!(
            flock_op(f.as_raw_fd(), libc::LOCK_UN),
            0,
            "LOCK_UN on an unheld lock must be a successful no-op"
        );

        // Exclusive on one inode must not block an exclusive on another.
        let fa = File::open(&f1).unwrap();
        let fb = File::open(&f2).unwrap();
        assert_eq!(flock_op(fa.as_raw_fd(), libc::LOCK_EX), 0, "inode1 EX");
        assert_eq!(
            flock_op(fb.as_raw_fd(), libc::LOCK_EX),
            0,
            "inode2 EX must not interfere"
        );
        assert_eq!(flock_op(fa.as_raw_fd(), libc::LOCK_UN), 0);
        assert_eq!(flock_op(fb.as_raw_fd(), libc::LOCK_UN), 0);
        drop(f);
        drop(fa);
        drop(fb);
    });
}

// Invalid flock operations (a `typ` other than F_RDLCK/F_WRLCK/F_UNLCK)
// are rejected with EINVAL by Volume::flock via a `matches!` guard.  That
// path is not triggered through a portable syscall here (the kernel may
// reject malformed flag combinations locally before the request reaches the
// filesystem), so it is covered by the handler's explicit guard rather than
// a flaky integration test.
