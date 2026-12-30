//! Per-platform IO primitives.
//!
//! This module provides a uniform `pub(crate)` interface over the
//! platform-specific IO operations that fsys needs: direct-IO file opening,
//! positioned read/write, durability flushes, atomic rename, parent-directory
//! sync, optimised file copy, and sector-size probing.
//!
//! Each submodule implements the same set of functions for its target OS.
//! The active submodule is aliased to `imp` and its symbols are re-exported
//! from this module so callers can write `crate::platform::open_write_new(…)`
//! without knowing which platform is active.
//!
//! # Platform-specific behavior
//!
//! - **Linux** (`platform/linux.rs`): `O_DIRECT`, `pwrite`/`pread`,
//!   `fdatasync`, `fsync`, `copy_file_range`, `renameat2`-with-fallback.
//! - **macOS** (`platform/macos.rs`): `F_NOCACHE`, `pwrite`/`pread`,
//!   `F_FULLFSYNC`, `clonefile`-with-fallback.
//! - **Windows** (`platform/windows.rs`): `CreateFileW` with
//!   `FILE_FLAG_NO_BUFFERING|WRITE_THROUGH`, `ReadFile`/`WriteFile`,
//!   `FlushFileBuffers`, `MoveFileExW`.
//! - **Unknown** (`platform/unknown.rs`): pure `std::fs` fallback.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

// io_uring wrapper — Linux only. Lazy-init per-Handle ring used by
// `Method::Direct`'s elite path (locked decision #1 in
// `.dev/DECISIONS-0.5.0.md`). Falls back to `pwrite` + `fdatasync`
// when `io_uring_setup(2)` is unavailable.
#[cfg(target_os = "linux")]
pub(crate) mod linux_iouring;

// io_uring kernel-feature probe — Linux only. Runs a single
// process-wide probe (cached via OnceLock) for the elite setup
// flags COOP_TASKRUN / SINGLE_ISSUER / DEFER_TASKRUN, then
// applies the supported subset to every ring built by the
// crate. New in 0.9.4.
#[cfg(target_os = "linux")]
pub(crate) mod iouring_features;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as imp;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows as imp;

// Windows NVMe passthrough flush via `IOCTL_STORAGE_PROTOCOL_COMMAND`
// (locked decision D-2 in `.dev/DECISIONS-0.6.0.md`). Capability
// detection at first Direct op; falls back to
// `FILE_FLAG_WRITE_THROUGH` when the IOCTL is unavailable.
#[cfg(target_os = "windows")]
pub(crate) mod windows_nvme;

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
mod unknown;
#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
use unknown as imp;

// ──────────────────────────────────────────────────────────────────────────────
// Aligned-buffer utility for Direct IO.
//
// Direct IO requires that buffer address, length, and file offset are all
// multiples of the logical sector size (typically 512 or 4096 bytes).
// When the caller's data does not meet these requirements, fsys allocates a
// heap-aligned scratch buffer, copies the data in, and writes from the aligned
// address.
//
// Allocation cost: one `alloc + dealloc` per Direct IO operation on
// unaligned input; there is no stack-buffer fast path.
// ──────────────────────────────────────────────────────────────────────────────

use std::alloc::{self, Layout};
use std::ptr::NonNull;

/// Heap-allocated buffer with a guaranteed minimum alignment.
///
/// Wraps a raw allocation so the memory is freed on drop even if the
/// operation fails part-way through.
pub(crate) struct AlignedBuf {
    ptr: NonNull<u8>,
    layout: Layout,
    /// Usable length of the allocation (may be larger than requested due to
    /// sector-size rounding).
    pub(crate) len: usize,
}

impl AlignedBuf {
    /// Allocates `size` bytes aligned to `align` bytes, zero-initialised.
    ///
    /// Returns an error if `align` is not a power of two, if `size` is
    /// zero, or if the allocator returns null. Zero size is rejected
    /// because `alloc_zeroed` requires `layout.size() > 0` — call sites
    /// must short-circuit empty input before reaching this function.
    pub(crate) fn new(size: usize, align: usize) -> crate::Result<Self> {
        if size == 0 {
            return Err(crate::Error::AlignmentRequired {
                detail: "AlignedBuf::new called with size=0; callers must short-circuit empty Direct IO before reaching the buffer allocator",
            });
        }
        let layout =
            Layout::from_size_align(size, align).map_err(|_| crate::Error::AlignmentRequired {
                detail: "invalid size/align combination for Direct IO buffer",
            })?;
        // SAFETY: layout.size() > 0 enforced by the guard above; align
        // is a power of two enforced by Layout::from_size_align.
        let ptr = unsafe { alloc::alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).ok_or(crate::Error::Io(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "Direct IO aligned buffer allocation failed",
        )))?;
        Ok(AlignedBuf {
            ptr,
            layout,
            len: size,
        })
    }

    /// Returns a shared slice of the allocation.
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr is valid, non-null, and len ≤ layout.size().
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Returns a mutable slice of the allocation.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid, non-null, mutable, and len ≤ layout.size().
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: ptr was returned by alloc_zeroed with this exact layout.
        unsafe { alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

// SAFETY: `AlignedBuf` owns its allocation exclusively (the
// pointer is never duplicated; `Drop` is the only deallocator),
// so transferring ownership across threads is sound — same
// reasoning as `Vec<u8>`. `NonNull<u8>` is `!Send + !Sync` by
// default only because it might in general represent an aliased
// pointer; here it does not.
unsafe impl Send for AlignedBuf {}
// SAFETY: shared `&AlignedBuf` access is read-only via
// `as_slice`, which is the same access shape as `&[u8]`. No
// interior mutability is possible.
unsafe impl Sync for AlignedBuf {}

/// Rounds `n` up to the next multiple of `align`.
///
/// `align` must be a power of two and non-zero.
#[inline]
pub(crate) fn round_up(n: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two(), "align must be a power of two");
    (n + align - 1) & !(align - 1)
}

// ──────────────────────────────────────────────────────────────────────────────
// Public(crate) cross-platform API — delegates to the active platform module.
// ──────────────────────────────────────────────────────────────────────────────

/// Opens `path` for writing as a new (must-not-exist) file.
///
/// Returns the file and a flag indicating whether Direct IO was actually
/// activated. When `use_direct` is `true` but the filesystem rejects it
/// (e.g. tmpfs on Linux), the file is re-opened without Direct IO and the
/// returned flag is `false`.
///
/// # Platform-specific behavior
///
/// - Linux: `O_WRONLY|O_CREAT|O_EXCL`, optionally `|O_DIRECT`.
/// - macOS: standard create-new open, then `fcntl(F_NOCACHE, 1)` when
///   `use_direct` is true.
/// - Windows: `CreateFileW(CREATE_NEW)`, optionally with
///   `FILE_FLAG_NO_BUFFERING|FILE_FLAG_WRITE_THROUGH`.
/// - Unknown: `std::fs::OpenOptions` create-new.
#[inline]
pub(crate) fn open_write_new(
    path: &std::path::Path,
    use_direct: bool,
) -> crate::Result<(std::fs::File, bool)> {
    imp::open_write_new(path, use_direct)
}

/// Opens `path` for reading.
///
/// Returns the file and a flag indicating whether Direct IO is active.
///
/// # Platform-specific behavior
///
/// Same Direct IO semantics as [`open_write_new`], but with read-only access.
#[inline]
pub(crate) fn open_read(
    path: &std::path::Path,
    use_direct: bool,
) -> crate::Result<(std::fs::File, bool)> {
    imp::open_read(path, use_direct)
}

/// Opens `path` for appending (creates if missing).
///
/// Always uses standard (non-Direct) IO. `O_APPEND` / `FILE_APPEND_DATA`
/// ensures OS-level atomicity for writes up to `PIPE_BUF` bytes on POSIX.
#[inline]
pub(crate) fn open_append(path: &std::path::Path) -> crate::Result<std::fs::File> {
    imp::open_append(path)
}

/// Opens `path` for random-access writing (existing file, no truncation).
///
/// Used by [`crate::Handle::write_at`]. Direct IO is **not** used here
/// because arbitrary offsets would require a costly read-modify-write cycle
/// on every unaligned access. See the `write_at` doc comment for details.
#[inline]
pub(crate) fn open_write_at(path: &std::path::Path) -> crate::Result<std::fs::File> {
    imp::open_write_at(path)
}

/// Writes `data` to `file` using standard (buffered) IO.
///
/// Used when Direct IO is not active.
#[inline]
pub(crate) fn write_all(file: &std::fs::File, data: &[u8]) -> crate::Result<()> {
    imp::write_all(file, data)
}

/// Writes `data` to `file` using Direct IO, with internal alignment handling.
///
/// If `data` length is not a multiple of `sector_size`, the remainder is
/// zero-padded in an aligned scratch buffer before the write. This matches
/// the kernel's requirement that every `O_DIRECT` write is sector-aligned.
///
/// # Platform-specific behavior
///
/// - Linux: `pwrite(2)` loop with an aligned buffer, starting at offset 0.
/// - macOS: the same `pwrite(2)` loop from offset 0 on an `F_NOCACHE` fd.
///   `F_NOCACHE` does not flush the drive cache; durability needs a
///   following [`sync_data`] (`F_FULLFSYNC`).
/// - Windows: `WriteFile` at the handle's cursor through a
///   `FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH` handle with an
///   aligned buffer, in chunks of at most 2 GiB (a sector multiple).
/// - Unknown: delegates to [`write_all`] (no Direct IO on unknown platforms).
#[inline]
pub(crate) fn write_all_direct(
    file: &std::fs::File,
    data: &[u8],
    sector_size: u32,
) -> crate::Result<()> {
    imp::write_all_direct(file, data, sector_size)
}

/// Writes `data` to `file` at `offset` bytes using standard IO.
///
/// Uses `pwrite(2)` on Unix and `WriteFile` with the offset in an
/// `OVERLAPPED` struct on Windows, so concurrent callers on one handle
/// never race on a shared cursor. This is **not** crash-atomic: a power
/// failure mid-write may leave the file in a partially updated state.
/// Callers that need crash safety should use [`crate::Handle::write`]
/// instead.
#[inline]
pub(crate) fn write_at(file: &std::fs::File, offset: u64, data: &[u8]) -> crate::Result<()> {
    imp::write_at(file, offset, data)
}

/// Sector-aligned positioned write for Direct IO file handles.
///
/// **Pre-conditions** (caller-enforced — not validated here on the
/// hot path; violations surface as kernel `EINVAL`):
/// - `data.as_ptr()` is sector-aligned.
/// - `data.len()` is a multiple of the underlying device's sector size.
/// - `offset` is a multiple of the sector size.
///
/// Used by the direct-IO journal log buffer (`JournalOptions::direct(true)`),
/// which owns an `AlignedBuf` and flushes only at sector boundaries.
#[inline]
pub(crate) fn write_at_direct(file: &std::fs::File, offset: u64, data: &[u8]) -> crate::Result<()> {
    imp::write_at_direct(file, offset, data)
}

/// Reads the entire content of `file` into a `Vec<u8>`.
#[inline]
pub(crate) fn read_all(file: &std::fs::File) -> crate::Result<Vec<u8>> {
    imp::read_all(file)
}

/// Reads the entire content of `file` into a `Vec<u8>` using Direct IO.
///
/// Allocates an aligned buffer of `file_size` rounded up to the next
/// sector boundary, reads, then trims to `file_size`.
#[inline]
pub(crate) fn read_all_direct(
    file: &std::fs::File,
    file_size: u64,
    sector_size: u32,
) -> crate::Result<Vec<u8>> {
    imp::read_all_direct(file, file_size, sector_size)
}

/// Reads up to `len` bytes from `file` starting at `offset`.
///
/// Returns fewer bytes when the file ends first, and an empty buffer when
/// `offset` is at or past the end. The read position comes from the call
/// (`pread(2)` on Unix, `OVERLAPPED` offsets on Windows), so concurrent
/// callers on the same handle do not race on a shared cursor.
///
/// The buffer never grows past what the file can supply (rounded up to
/// 64 KiB): see [`read_range_with`].
///
/// On `O_DIRECT` / `FILE_FLAG_NO_BUFFERING` handles the request length
/// and offset reach the kernel unchanged (for any `len` up to 64 KiB, or
/// any sector-multiple `len` within the file), but the returned `Vec` is
/// not sector-aligned, so such reads only succeed when the allocator
/// happens to return a suitably aligned buffer.
#[inline]
pub(crate) fn read_range(file: &std::fs::File, offset: u64, len: usize) -> crate::Result<Vec<u8>> {
    imp::read_range(file, offset, len)
}

/// Allocation granule for range reads: the up-front buffer for a
/// regular file is `size - offset` rounded up to this, and buffers for
/// files of unknown size (pipes, character devices, procfs) grow in
/// steps of at least this much.
const RANGE_READ_GROW_STEP: usize = 64 * 1024;

/// Shared body of every platform's `read_range`.
///
/// `read_at(buf, pos)` is the platform's positioned read: it fills a
/// prefix of `buf` from file offset `pos` and returns the byte count
/// (`0` at end of file). `ErrorKind::Interrupted` is retried.
///
/// Allocation is bounded by what the file can supply, never by `len`
/// alone. For a regular file the buffer is `min(len, size - offset
/// rounded up to 64 KiB)` from one `fstat`; an `offset` at or past the
/// end returns an empty buffer without reading. The rounding keeps the
/// first request at the caller's full length in the common cases, which
/// matters on `O_DIRECT` handles where a request shorter than a sector
/// is rejected; the kernel's short read at end of file then trims the
/// result. For other file types the buffer grows in 64 KiB (or
/// doubling) steps as data arrives, up to `len`.
pub(crate) fn read_range_with(
    file: &std::fs::File,
    offset: u64,
    len: usize,
    mut read_at: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
) -> crate::Result<Vec<u8>> {
    let meta = file.metadata().map_err(crate::Error::Io)?;
    let (initial, can_grow) = if meta.is_file() {
        let available = meta.len().saturating_sub(offset);
        let step = RANGE_READ_GROW_STEP as u64;
        let rounded = available
            .checked_add(step - 1)
            .map_or(u64::MAX, |v| v / step * step);
        let cap = usize::try_from(rounded).unwrap_or(usize::MAX);
        (len.min(cap), false)
    } else {
        (len.min(RANGE_READ_GROW_STEP), true)
    };

    let mut buf = vec![0u8; initial];
    let mut total = 0usize;
    loop {
        if total == buf.len() {
            if !can_grow || total >= len {
                break;
            }
            let grow = (len - total).min(RANGE_READ_GROW_STEP.max(buf.len()));
            buf.resize(total + grow, 0);
        }
        let pos = offset.checked_add(total as u64).ok_or_else(|| {
            crate::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "read_range: offset overflow",
            ))
        })?;
        match read_at(&mut buf[total..], pos) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(crate::Error::Io(e)),
        }
    }
    buf.truncate(total);
    Ok(buf)
}

/// Flushes data-only (equivalent of `fdatasync`).
///
/// On platforms without `fdatasync` (macOS, Windows), falls back to a
/// full flush. The caller is responsible for updating `active_method()`
/// when this fallback occurs.
///
/// # Platform-specific behavior
///
/// - Linux: `fdatasync(2)`.
/// - macOS: `fcntl(F_FULLFSYNC)`, which also flushes the drive's write
///   cache. File systems that reject `F_FULLFSYNC` (`ENOTSUP`,
///   `EOPNOTSUPP`, `EINVAL`) get `fsync(2)` instead. This is the call
///   that makes a `Method::Direct` (`F_NOCACHE`) write durable on macOS.
/// - Windows: `FlushFileBuffers`.
/// - Unknown: `File::sync_all`.
#[inline]
pub(crate) fn sync_data(file: &std::fs::File) -> crate::Result<()> {
    imp::sync_data(file)
}

/// Full file flush (equivalent of `fsync` / `F_FULLFSYNC`).
///
/// Same per-platform primitives as [`sync_data`] except on Linux, where
/// this is `fsync(2)`.
#[inline]
pub(crate) fn sync_full(file: &std::fs::File) -> crate::Result<()> {
    imp::sync_full(file)
}

/// 0.9.4 — Sets the per-file NVMe write-lifetime hint
/// (`F_SET_RW_HINT` on Linux).
///
/// `hint_ordinal` is the 0-based discriminant of
/// [`crate::WriteLifetimeHint`]:
/// `0 = Short`, `1 = Medium`, `2 = Long`, `3 = Extreme`.
///
/// **Platforms:**
/// - **Linux**: applies the `F_SET_RW_HINT` fcntl. Failure
///   (older kernels, drives without multi-stream, FS rejection)
///   returns `Err` — the journal-open path swallows the error
///   because the hint is advisory.
/// - **macOS / Windows / unknown**: silent no-op. The hint
///   primitive doesn't exist; returning `Ok(())` is the honest
///   answer (we successfully did nothing).
#[inline]
#[cfg_attr(
    not(target_os = "linux"),
    allow(unused_variables, clippy::needless_pass_by_value)
)]
pub(crate) fn set_write_lifetime_hint(file: &std::fs::File, hint_ordinal: u8) -> crate::Result<()> {
    #[cfg(target_os = "linux")]
    {
        imp::fcntl_set_rw_hint(file, hint_ordinal)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

/// 0.9.5 — Punches a hole in `file` at `[offset, offset + len)`.
///
/// After the call, the byte range still exists logically (the
/// file size is unchanged) but reads return zeros, and the
/// underlying storage blocks are released to the filesystem
/// free pool. Most modern filesystems issue NVMe TRIM to the
/// device automatically as part of the operation.
///
/// **Per-platform implementation:**
/// - **Linux**: `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)`.
/// - **macOS**: `fcntl(F_PUNCHHOLE)` with `fpunchhole_t` payload on the
///   whole file-system blocks inside the range (clipped to EOF); the
///   unaligned head and tail are overwritten with zeros, so those
///   partial blocks stay allocated.
/// - **Windows**: `DeviceIoControl(FSCTL_SET_ZERO_DATA)`. The range
///   always reads back as zeros, but NTFS only releases the clusters
///   for files marked sparse, and fsys never sets the sparse flag: on
///   files fsys created, the call zero-fills without freeing space.
/// - **Other**: returns `Err(Error::Io)` with `Unsupported` kind.
///
/// Returns `Err` on filesystems that don't support hole-punching
/// (older ext2, vfat, certain FUSE mounts). Caller's data is
/// unchanged on error.
#[inline]
pub(crate) fn punch_hole(file: &std::fs::File, offset: u64, len: u64) -> crate::Result<()> {
    // 0.9.6 — every platform module (linux/macos/windows/unknown)
    // exposes a `punch_hole` symbol. The unknown-platform impl
    // returns `Err(Unsupported)` honestly rather than the dispatch
    // hardcoding it (pre-0.9.6 had the branch here, with no
    // corresponding `unknown::punch_hole`, making the module
    // surface asymmetric).
    imp::punch_hole(file, offset, len)
}

/// 0.9.5 — Zero-fills `file` at `[offset, offset + len)`.
///
/// On capable Linux + NVMe configurations the kernel translates
/// this into an NVMe `WRITE ZEROES` command — the drive marks
/// the range as zeros without host→device data transfer. On
/// other platforms / configurations the implementation falls
/// back to positioned writes of a zero buffer
/// ([`zero_fill_by_writes`]).
///
/// **Per-platform implementation:**
/// - **Linux**: `fallocate(FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE)`;
///   on file systems that reject it with `EOPNOTSUPP` (tmpfs, many
///   FUSE mounts), the zero-buffer writes.
/// - **macOS / Windows / other**: the zero-buffer writes. (On Windows
///   this is not `FSCTL_SET_ZERO_DATA`; that IOCTL is only used by
///   [`punch_hole`].)
///
/// `fallocate` with `KEEP_SIZE` never changes the file size; the
/// zero-buffer writes extend the file when the range runs past EOF.
#[inline]
pub(crate) fn zero_range(file: &std::fs::File, offset: u64, len: u64) -> crate::Result<()> {
    #[cfg(target_os = "linux")]
    {
        imp::zero_range(file, offset, len)
    }
    #[cfg(not(target_os = "linux"))]
    {
        zero_fill_by_writes(file, offset, len)
    }
}

/// Writes zeros over `[offset, offset + len)` with the platform's
/// positioned [`write_at`], 8 KiB at a time from a stack buffer.
///
/// `offset + len` overflowing `u64` is an `InvalidInput` error rather
/// than a wrapped offset.
pub(crate) fn zero_fill_by_writes(
    file: &std::fs::File,
    offset: u64,
    len: u64,
) -> crate::Result<()> {
    if len == 0 {
        return Ok(());
    }
    if offset.checked_add(len).is_none() {
        return Err(crate::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "zero-fill range overflows u64",
        )));
    }
    let zeros = [0u8; 8192];
    let mut written = 0u64;
    while written < len {
        let chunk = (len - written).min(zeros.len() as u64) as usize;
        write_at(file, offset + written, &zeros[..chunk])?;
        written += chunk as u64;
    }
    Ok(())
}

/// 0.9.4 — Barrier-grade sync. Cheaper than [`sync_full`]
/// where the platform supports it.
///
/// **Platform mapping:**
/// - **macOS:** `fcntl(F_BARRIERFSYNC)` — ordering guarantee
///   without forcing the drive to flush its write cache to
///   media. Crash-safe **only** on drives with PLP (or when
///   paired with an eventual `sync_full` at a commit
///   boundary). Dramatically cheaper than `F_FULLFSYNC` on
///   Apple Silicon NVMe.
/// - **Linux:** `fdatasync(2)` — already barrier-grade by
///   default; same as `sync_data`.
/// - **Windows:** returns immediately when the handle was opened
///   with `FILE_FLAG_WRITE_THROUGH` (every write on it was already
///   durable when `WriteFile` returned); otherwise calls
///   `FlushFileBuffers`, the same as [`sync_full`]. The default
///   buffered journal handle is not write-through, so on Windows
///   `SyncMode::Barrier` costs the same as `SyncMode::Full` there.
/// - **Unknown:** falls back to `sync_data`.
///
/// **Used internally** by [`crate::JournalHandle::sync_through`]
/// when the journal was opened with
/// `JournalOptions::sync_mode(SyncMode::Barrier)`. The default
/// `SyncMode::Full` retains the pre-0.9.4 behaviour (every
/// `sync_through` calls `sync_data` → `fsync`/`F_FULLFSYNC`).
#[inline]
pub(crate) fn sync_barrier(file: &std::fs::File) -> crate::Result<()> {
    #[cfg(target_os = "macos")]
    {
        imp::sync_barrier(file)
    }
    #[cfg(target_os = "linux")]
    {
        // fdatasync IS the barrier-grade primitive on Linux.
        imp::sync_data(file)
    }
    #[cfg(target_os = "windows")]
    {
        imp::sync_barrier(file)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        imp::sync_data(file)
    }
}

/// Atomically renames `from` to `to`, replacing `to` if it exists.
///
/// # Platform-specific behavior
///
/// - Unix: POSIX `rename(2)`, which is atomic within the same filesystem.
/// - Windows: `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING |
///   MOVEFILE_WRITE_THROUGH`.
#[inline]
pub(crate) fn atomic_rename(from: &std::path::Path, to: &std::path::Path) -> crate::Result<()> {
    imp::atomic_rename(from, to)
}

/// Opens the parent directory and calls `fsync` on it.
///
/// Required on Linux and macOS after an atomic rename to guarantee that the
/// directory entry update is durable. A bare file name (`"file"`, whose
/// `parent()` is the empty path) syncs the current directory.
///
/// # Platform-specific behavior
///
/// - Linux: `fsync(2)` on the directory.
/// - macOS: `fcntl(F_FULLFSYNC)` on the directory, `fsync(2)` where the
///   file system rejects `F_FULLFSYNC`.
/// - Windows: opens the directory with `FILE_FLAG_BACKUP_SEMANTICS` and
///   `FILE_WRITE_DATA` access (no administrator rights needed) and calls
///   `FlushFileBuffers`, which commits the rename's directory-entry
///   change. File systems that cannot flush a directory handle
///   (`ERROR_INVALID_FUNCTION`, `ERROR_NOT_SUPPORTED`,
///   `ERROR_INVALID_PARAMETER`) are treated as success, which is what this
///   function did unconditionally before 1.1.1.
/// - Other Unix (the BSDs): `fsync(2)` on the directory.
/// - Other targets: no-op.
#[inline]
pub(crate) fn sync_parent_dir(path: &std::path::Path) -> crate::Result<()> {
    imp::sync_parent_dir(path)
}

/// `true` for the errno values a file system returns from `fsync` on a
/// directory when it cannot sync directories at all. Any other error is
/// a real failure.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn directory_sync_unsupported(code: Option<i32>) -> bool {
    // ENOTSUP and EOPNOTSUPP are the same number on Linux, not on macOS.
    code.is_some_and(|c| c == libc::EINVAL || c == libc::ENOTSUP || c == libc::EOPNOTSUPP)
}

/// Directory that holds `path`: its parent, or `"."` when `path` is a
/// bare file name (whose `parent()` is the empty path, which no OS can
/// open) or has no parent at all.
// Unused only on non-Unix, non-Windows fallback targets, whose
// `sync_parent_dir` is a no-op.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) fn parent_or_current_dir(path: &std::path::Path) -> &std::path::Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    }
}

/// Copies `src` to `dst` using the best available platform primitive.
///
/// # Platform-specific behavior
///
/// - Linux: `copy_file_range(2)` for same-filesystem copies; `std::fs::copy`
///   fallback.
/// - macOS: `clonefile(2)` when available; `std::fs::copy` fallback.
/// - Windows: ReFS block clone (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`) when
///   the source volume supports it; `std::fs::copy` otherwise or on any
///   clone failure (a destination the clone attempt created is removed
///   first).
/// - Unknown: `std::fs::copy`.
#[inline]
pub(crate) fn copy_file(src: &std::path::Path, dst: &std::path::Path) -> crate::Result<u64> {
    imp::copy_file(src, dst)
}

/// Probes the logical sector / block size for the filesystem hosting `path`.
///
/// Returns a conservative default of `512` when the probe is unavailable.
/// The sector size is used to set up aligned scratch buffers for Direct IO.
#[inline]
pub(crate) fn probe_sector_size(path: &std::path::Path) -> u32 {
    imp::probe_sector_size(path)
}

/// Returns `true` when Direct IO is potentially available on this platform.
///
/// A `true` result means the kernel-level API exists; actual availability
/// depends on the filesystem and is confirmed at file-open time.
// Only the per-platform unit tests call this today; it stays as the one
// place that states each platform's Direct IO answer.
#[allow(dead_code)]
#[inline]
pub(crate) fn probe_direct_io_available() -> bool {
    imp::probe_direct_io_available()
}

// ─────────────────────────────────────────────────────────────────────────
// Storage-engine primitives — extent preallocation + access-pattern hints
// ─────────────────────────────────────────────────────────────────────────

/// Pre-allocates `len` bytes of disk space for `file` starting at
/// `offset`. Reserves filesystem extents up-front so subsequent writes
/// don't trigger allocation in the IO hot path. Critical for
/// high-throughput WAL workloads where allocation jitter creates
/// long-tail latency.
///
/// # Platform-specific behavior
///
/// - **Linux:** `fallocate(fd, FALLOC_FL_KEEP_SIZE, offset, len)` —
///   reserves extents without changing the logical file size. The
///   journal can then write into the pre-allocated region knowing the
///   filesystem won't need to allocate blocks mid-write. On
///   filesystems that don't support fallocate (some FUSE, network),
///   falls back to `posix_fallocate` which writes zeros.
/// - **macOS:** `fcntl(fd, F_PREALLOCATE, ...)` with
///   `F_ALLOCATECONTIG | F_ALLOCATEALL` flags. Falls back to
///   `F_ALLOCATEALL` alone if contiguous allocation fails.
///   `F_PREALLOCATE` allocates relative to the file's current
///   allocation, so only the shortfall between `offset + len` and the
///   bytes already allocated (`st_blocks * 512`) is requested; a range
///   that is already covered is a no-op.
/// - **Windows:** `SetFileInformationByHandle(FileAllocationInfo)`
///   reserves clusters up to `offset + len` without moving EOF. The
///   reservation only grows: a request already covered by the current
///   `AllocationSize` is a no-op. `SetFileValidData` is not used, so
///   NTFS still zero-fills lazily on first write.
/// - **Unknown:** no-op (succeeds; the OS allocates on write).
///
/// # Errors
///
/// - [`Error::Io`](crate::Error::Io) on the underlying syscall failure.
#[inline]
pub(crate) fn preallocate(file: &std::fs::File, offset: u64, len: u64) -> crate::Result<()> {
    imp::preallocate(file, offset, len)
}

/// Hints the kernel about how `file` will be accessed in the
/// `[offset, offset+len)` byte range. The kernel uses these hints
/// to drive page-cache pre-fetch, eviction, and read-ahead policy.
///
/// `len = 0` means "the rest of the file from `offset` onward."
///
/// See [`crate::Advice`] for the available hint variants.
#[inline]
pub(crate) fn advise(
    file: &std::fs::File,
    offset: u64,
    len: u64,
    advice: crate::Advice,
) -> crate::Result<()> {
    imp::advise(file, offset, len, advice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_round_up_no_op_when_aligned() {
        assert_eq!(round_up(512, 512), 512);
        assert_eq!(round_up(4096, 512), 4096);
    }

    #[test]
    fn test_round_up_pads_to_next_boundary() {
        assert_eq!(round_up(1, 512), 512);
        assert_eq!(round_up(513, 512), 1024);
        assert_eq!(round_up(4097, 4096), 8192);
    }

    #[test]
    fn test_round_up_zero_returns_zero() {
        assert_eq!(round_up(0, 512), 0);
    }

    #[test]
    fn test_aligned_buf_creates_and_drops_cleanly() {
        let buf = AlignedBuf::new(4096, 512).expect("alloc aligned buf");
        assert_eq!(buf.len, 4096);
        assert!(buf.as_slice().iter().all(|&b| b == 0), "must be zero-init");
    }

    #[test]
    fn test_aligned_buf_write_and_read() {
        let mut buf = AlignedBuf::new(512, 512).expect("alloc");
        buf.as_mut_slice()[0] = 0xAB;
        assert_eq!(buf.as_slice()[0], 0xAB);
    }

    #[test]
    fn test_probe_sector_size_returns_nonzero() {
        let path = std::env::temp_dir();
        let size = probe_sector_size(&path);
        assert!(
            size >= 512,
            "sector size must be at least 512, got {}",
            size
        );
    }

    fn range_tmp(tag: &str, contents: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "fsys_platform_range_{}_{}",
            std::process::id(),
            tag
        ));
        std::fs::write(&path, contents).expect("seed");
        path
    }

    #[test]
    fn test_read_range_returns_requested_bytes() {
        let path = range_tmp("mid", b"0123456789");
        let f = std::fs::File::open(&path).expect("open");
        assert_eq!(read_range(&f, 2, 4).expect("read"), b"2345");
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_range_short_at_eof_and_empty_past_eof() {
        let path = range_tmp("eof", b"hello");
        let f = std::fs::File::open(&path).expect("open");
        assert_eq!(read_range(&f, 3, 100).expect("tail"), b"lo");
        assert!(read_range(&f, 5, 10).expect("at eof").is_empty());
        assert!(read_range(&f, u64::MAX, 10)
            .expect("far past eof")
            .is_empty());
        assert!(read_range(&f, 0, 0).expect("zero len").is_empty());
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_range_huge_len_does_not_allocate_len() {
        // usize::MAX would abort the process if it were allocated.
        let path = range_tmp("huge", b"abc");
        let f = std::fs::File::open(&path).expect("open");
        assert_eq!(read_range(&f, 0, usize::MAX).expect("read"), b"abc");
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_range_with_keeps_full_request_length_for_short_tail() {
        // A 1000-byte file read at 0 for 4096 bytes: the first request
        // must still ask for 4096 bytes (an O_DIRECT read of a partial
        // final sector needs the full sector length), then stop at EOF.
        let path = range_tmp("fullreq", &[7u8; 1000]);
        let f = std::fs::File::open(&path).expect("open");
        let mut requests = Vec::new();
        let got = read_range_with(&f, 0, 4096, |buf, pos| {
            requests.push((pos, buf.len()));
            let start = usize::try_from(pos).expect("pos");
            let n = buf.len().min(1000usize.saturating_sub(start));
            buf[..n].fill(7);
            Ok(n)
        })
        .expect("read");
        assert_eq!(got.len(), 1000);
        assert_eq!(requests, vec![(0, 4096), (1000, 3096)]);
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_range_with_retries_interrupted_and_stops_at_zero() {
        let path = range_tmp("interrupt", b"abcdef");
        let f = std::fs::File::open(&path).expect("open");
        let mut calls = 0;
        let got = read_range_with(&f, 0, 6, |buf, pos| {
            calls += 1;
            if calls == 1 {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            // Two bytes per call.
            let src = b"abcdef";
            let start = pos as usize;
            let n = buf.len().min(2).min(src.len() - start);
            buf[..n].copy_from_slice(&src[start..start + n]);
            Ok(n)
        })
        .expect("read");
        assert_eq!(got, b"abcdef");
        assert_eq!(calls, 4);
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_read_range_with_propagates_errors() {
        let path = range_tmp("err", b"abc");
        let f = std::fs::File::open(&path).expect("open");
        let err = read_range_with(&f, 0, 3, |_, _| Err(std::io::Error::other("boom")))
            .expect_err("must fail");
        assert!(matches!(err, crate::Error::Io(_)));
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_parent_or_current_dir_maps_bare_name_to_dot() {
        use std::path::Path;
        assert_eq!(parent_or_current_dir(Path::new("file")), Path::new("."));
        assert_eq!(parent_or_current_dir(Path::new("")), Path::new("."));
        assert_eq!(parent_or_current_dir(Path::new("a/b")), Path::new("a"));
    }

    #[test]
    fn test_sync_parent_dir_accepts_bare_file_name() {
        // `Path::new("x").parent()` is `Some("")`; opening "" fails with
        // ENOENT, so this used to error on Linux and macOS.
        sync_parent_dir(std::path::Path::new("fsys-bare-name-that-need-not-exist"))
            .expect("bare file name syncs the current directory");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_directory_sync_unsupported_classification() {
        for code in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
            assert!(directory_sync_unsupported(Some(code)), "{code}");
        }
        for code in [
            libc::EIO,
            libc::ENOSPC,
            libc::EACCES,
            libc::ENOENT,
            libc::EBADF,
        ] {
            assert!(!directory_sync_unsupported(Some(code)), "{code}");
        }
        assert!(!directory_sync_unsupported(None));
    }

    #[test]
    fn test_sync_parent_dir_errors_for_missing_directory() {
        let missing = std::env::temp_dir()
            .join(format!("fsys_no_such_dir_{}", std::process::id()))
            .join("file");
        assert!(sync_parent_dir(&missing).is_err());
    }

    #[test]
    fn test_zero_range_zeroes_exactly_the_range() {
        let path = range_tmp("zero", &[0xEEu8; 20_000]);
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open");
        zero_range(&f, 100, 9_000).expect("zero");
        zero_fill_by_writes(&f, 15_000, 1).expect("zero one");
        drop(f);
        let data = std::fs::read(&path).expect("read");
        assert_eq!(data.len(), 20_000);
        assert!(data[..100].iter().all(|&b| b == 0xEE));
        assert!(data[100..9_100].iter().all(|&b| b == 0));
        assert!(data[9_100..15_000].iter().all(|&b| b == 0xEE));
        assert_eq!(data[15_000], 0);
        assert!(data[15_001..].iter().all(|&b| b == 0xEE));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_zero_fill_by_writes_rejects_overflow() {
        let path = range_tmp("zero_ovf", b"x");
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open");
        assert!(zero_fill_by_writes(&f, u64::MAX, 2).is_err());
        assert!(zero_fill_by_writes(&f, 5, 0).is_ok());
        drop(f);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_probe_direct_io_available_returns_bool() {
        // Just check it compiles and doesn't panic.
        let _available = probe_direct_io_available();
    }
}
