//! Connection-scoped fault injection at the SQLite VFS / WAL file boundary.

use crate::{StorageFaultInjector, StorageFaultKind};
use anyhow::{Result, ensure};
use rusqlite::{Connection, Transaction, ffi};
use std::{
    cell::Cell,
    ffi::c_void,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[repr(C)]
struct WriteFaultMethods {
    sqlite: ffi::sqlite3_io_methods,
    fired: Cell<bool>,
}

#[repr(C)]
struct FsyncFaultMethods {
    sqlite: ffi::sqlite3_io_methods,
    fired: Cell<bool>,
}

#[repr(C)]
struct TornWalTailMethods {
    sqlite: ffi::sqlite3_io_methods,
    original: *const ffi::sqlite3_io_methods,
    fired: Cell<bool>,
}

#[repr(C)]
struct ReadFaultMethods {
    sqlite: ffi::sqlite3_io_methods,
    original: *const ffi::sqlite3_io_methods,
    injector: Arc<StorageFaultInjector>,
    closed: Arc<AtomicBool>,
}

struct RestoreMethods {
    file: *mut ffi::sqlite3_file,
    original: *const ffi::sqlite3_io_methods,
}

impl Drop for RestoreMethods {
    fn drop(&mut self) {
        // SAFETY: the WAL file belongs to the borrowed transaction's open connection.
        unsafe { (*self.file).pMethods = self.original };
    }
}

struct HookedFile {
    file: *mut ffi::sqlite3_file,
    original: *const ffi::sqlite3_io_methods,
    closed: Arc<AtomicBool>,
    // Keeps the heap-allocated `ReadFaultMethods` alive until `pMethods` is restored
    // (or `closed` is marked true inside `intercept_close`).
    methods: Box<ReadFaultMethods>,
}

// SAFETY: `HookedFile` is owned by `Store` alongside its `rusqlite::Connection`, which is
// `Send` and `!Sync`. The raw pointers belong exclusively to that connection and are always
// restored before the connection is dropped.
unsafe impl Send for HookedFile {}

/// Per-`Store` registry of active SQLite VFS read-fault hooks.
///
/// Must be declared BEFORE `conn: Connection` on `Store` so `Drop` restores native
/// `pMethods` pointers before SQLite closes the underlying file handles.
#[derive(Default)]
pub(super) struct ReadFaultHooks {
    active: AtomicBool,
    entries: Mutex<Vec<HookedFile>>,
}

impl ReadFaultHooks {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Ensures SQLite VFS `xRead` hooks are installed on the connection's main database and WAL
    /// files whenever `injector` has pending read faults (`ReadError` or `SilentPageBitFlip`),
    /// and flushes SQLite's page cache so the upcoming read reaches `xRead`. When no read fault
    /// is pending, flushes any tainted page cache after a prior bitflip and restores native hooks.
    pub(super) fn arm_if_pending(&self, conn: &Connection, injector: &Arc<StorageFaultInjector>) {
        if !injector.has_pending_read_fault() {
            if injector.take_page_cache_flush() {
                release_page_cache(conn);
            }
            if self.active.load(Ordering::Acquire) {
                self.restore_all();
            }
            return;
        }

        // Flush clean pages from SQLite's connection page cache so the next SELECT must read
        // from the main DB or WAL file via `xRead` instead of serving purely from RAM.
        let _ = injector.take_page_cache_flush();
        release_page_cache(conn);

        let mut entries = self.entries.lock().unwrap();
        entries.retain(|entry| !entry.closed.load(Ordering::Acquire));

        for op in [
            ffi::SQLITE_FCNTL_FILE_POINTER,
            ffi::SQLITE_FCNTL_JOURNAL_POINTER,
        ] {
            let mut file: *mut ffi::sqlite3_file = ptr::null_mut();
            // SAFETY: `conn` is open; `FILE_POINTER` / `JOURNAL_POINTER` write one
            // `sqlite3_file*` for the main database or WAL file (or leave null if unopened).
            let rc = unsafe {
                ffi::sqlite3_file_control(
                    conn.handle(),
                    c"main".as_ptr(),
                    op,
                    ptr::from_mut(&mut file).cast(),
                )
            };
            if rc != ffi::SQLITE_OK || file.is_null() {
                continue;
            }
            if entries.iter().any(|entry| entry.file == file) {
                continue;
            }
            // SAFETY: `file` is an open SQLite file handle belonging to `conn`.
            let original = unsafe { (*file).pMethods };
            if original.is_null() {
                continue;
            }
            let closed = Arc::new(AtomicBool::new(false));
            // SAFETY: SQLite keeps the native VFS methods table alive for this open file.
            let mut methods = Box::new(ReadFaultMethods {
                sqlite: unsafe { *original },
                original,
                injector: Arc::clone(injector),
                closed: Arc::clone(&closed),
            });
            methods.sqlite.xRead = Some(intercept_read);
            methods.sqlite.xClose = Some(intercept_close);
            let methods_ptr = ptr::from_ref(methods.as_ref()).cast::<ffi::sqlite3_io_methods>();
            // SAFETY: only this connection uses `file`; `methods` stays pinned on the heap in
            // `entries` until `restore_all()` or `intercept_close` restores `original`.
            unsafe { (*file).pMethods = methods_ptr };
            entries.push(HookedFile {
                file,
                original,
                closed,
                methods,
            });
        }
        let is_active = !entries.is_empty();
        self.active.store(is_active, Ordering::Release);
        if is_active {
            canban_types::dst_mark!("storage.wal_vfs_read_hook_armed");
        }
    }

    /// Restores native SQLite `pMethods` on all open hooked files and drops the wrapper tables.
    pub(super) fn restore_all(&self) {
        if !self.active.swap(false, Ordering::AcqRel) {
            return;
        }
        let mut entries = self.entries.lock().unwrap();
        for entry in entries.drain(..) {
            if !entry.closed.load(Ordering::Acquire) {
                let expected =
                    ptr::from_ref(entry.methods.as_ref()).cast::<ffi::sqlite3_io_methods>();
                // SAFETY: `entry.file` is still open (not closed via `intercept_close`) and
                // belongs to this `Store`'s connection.
                unsafe {
                    if (*entry.file).pMethods == expected {
                        (*entry.file).pMethods = entry.original;
                    }
                }
            }
        }
    }
}

impl Drop for ReadFaultHooks {
    fn drop(&mut self) {
        self.restore_all();
    }
}

/// Evicts clean cached pages from SQLite's connection page cache.
pub(super) fn release_page_cache(conn: &Connection) {
    // SAFETY: `conn` is a valid, exclusively-accessed SQLite connection.
    unsafe {
        ffi::sqlite3_db_release_memory(conn.handle());
    }
}

unsafe extern "C" fn fail_write(
    file: *mut ffi::sqlite3_file,
    _data: *const c_void,
    _size: std::ffi::c_int,
    _offset: ffi::sqlite3_int64,
) -> std::ffi::c_int {
    // SAFETY: only WriteFaultMethods contains this callback. Its first field is the
    // installed methods table, and this connection invokes it synchronously.
    let methods = unsafe { &*(*file).pMethods.cast::<WriteFaultMethods>() };
    methods.fired.set(true);
    ffi::SQLITE_IOERR_WRITE
}

unsafe extern "C" fn fail_sync(
    file: *mut ffi::sqlite3_file,
    _flags: std::ffi::c_int,
) -> std::ffi::c_int {
    // SAFETY: only FsyncFaultMethods contains this callback. Its first field is the
    // installed methods table, and this connection invokes it synchronously.
    let methods = unsafe { &*(*file).pMethods.cast::<FsyncFaultMethods>() };
    methods.fired.set(true);
    ffi::SQLITE_IOERR_FSYNC
}

unsafe extern "C" fn torn_wal_write(
    file: *mut ffi::sqlite3_file,
    data: *const c_void,
    size: std::ffi::c_int,
    offset: ffi::sqlite3_int64,
) -> std::ffi::c_int {
    // SAFETY: only TornWalTailMethods contains this callback. Its first field is the
    // installed methods table, and this connection invokes it synchronously.
    let methods = unsafe { &*(*file).pMethods.cast::<TornWalTailMethods>() };
    let Some(orig_write) = (unsafe { (*methods.original).xWrite }) else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    // Let the 32-byte WAL header and 24-byte WAL frame header write cleanly, then tear the
    // first full page payload write (`size > 32`) in half so partial uncommitted tail bytes
    // are physically written to `-wal` before returning `SQLITE_IOERR_WRITE`.
    if !methods.fired.get() && size > 32 && !data.is_null() {
        let torn_len = (size / 2).max(1);
        let _ = unsafe { orig_write(file, data, torn_len, offset) };
        methods.fired.set(true);
        return ffi::SQLITE_IOERR_WRITE;
    }
    unsafe { orig_write(file, data, size, offset) }
}

unsafe extern "C" fn intercept_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amt: std::ffi::c_int,
    offset: ffi::sqlite3_int64,
) -> std::ffi::c_int {
    // SAFETY: only ReadFaultMethods contains this callback. Its first field is the
    // installed methods table, and this connection invokes it synchronously.
    let methods = unsafe { &*(*file).pMethods.cast::<ReadFaultMethods>() };
    let Some(orig_read) = (unsafe { (*methods.original).xRead }) else {
        return ffi::SQLITE_IOERR_READ;
    };
    match methods.injector.peek_read_fault_kind() {
        Some(StorageFaultKind::ReadError) => {
            if methods.injector.take_read_error_fault() {
                return ffi::SQLITE_IOERR_READ;
            }
            unsafe { orig_read(file, buf, amt, offset) }
        }
        Some(StorageFaultKind::SilentPageBitFlip) => {
            let rc = unsafe { orig_read(file, buf, amt, offset) };
            if rc == ffi::SQLITE_OK && !buf.is_null() && amt >= 512 {
                // SAFETY: `orig_read` succeeded for `amt` bytes into `buf`.
                let slice =
                    unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), amt as usize) };
                // Skip Page 1 (`sqlite_schema` / 100-byte DB header), which SQLite may read
                // purely to inspect the file change counter without invoking `btreeInitPage`.
                // Target non-Page-1 table/index B-tree pages (valid page type flags 0x02, 0x05,
                // 0x0a, 0x0d): flipping bit 0 produces an invalid flag (0x03, 0x04, 0x0b, 0x0c)
                // that SQLite's B-tree layer deterministically detects as `SQLITE_CORRUPT`.
                let is_page_one = slice.len() >= 16 && &slice[..16] == b"SQLite format 3\0";
                if !is_page_one
                    && matches!(slice[0], 0x02 | 0x05 | 0x0a | 0x0d)
                    && methods.injector.take_silent_page_bitflip_fault()
                {
                    slice[0] ^= 0x01;
                }
            }
            rc
        }
        _ => unsafe { orig_read(file, buf, amt, offset) },
    }
}

unsafe extern "C" fn intercept_close(file: *mut ffi::sqlite3_file) -> std::ffi::c_int {
    // SAFETY: only ReadFaultMethods contains this callback. Its first field is the
    // installed methods table, and this connection invokes it synchronously.
    let methods = unsafe { &*(*file).pMethods.cast::<ReadFaultMethods>() };
    let original = methods.original;
    methods.closed.store(true, Ordering::Release);
    // Restore original methods before delegating close so `file` never holds a stale pointer.
    unsafe { (*file).pMethods = original };
    if let Some(orig_close) = unsafe { (*original).xClose } {
        unsafe { orig_close(file) }
    } else {
        ffi::SQLITE_OK
    }
}

/// Ask SQLite to commit using a failing WAL write (`SQLITE_IOERR_WRITE`) and return its real result.
pub(super) fn commit_with_write_error(
    tx: &Transaction<'_>,
) -> Result<(rusqlite::Result<()>, bool)> {
    let mut file: *mut ffi::sqlite3_file = ptr::null_mut();
    // SAFETY: the connection is open and used exclusively by Store::write_topic.
    // JOURNAL_POINTER writes one sqlite3_file pointer for the connection's main WAL.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            tx.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_JOURNAL_POINTER,
            ptr::from_mut(&mut file).cast(),
        )
    };
    ensure!(
        rc == ffi::SQLITE_OK && !file.is_null(),
        "SQLite WAL file unavailable for commit fault injection ({rc})"
    );
    // SAFETY: sqlite3_file_control returned the main pager's file, which remains open
    // throughout COMMIT in WAL mode. The original table has the format defined by SQLite.
    let original = unsafe { (*file).pMethods };
    ensure!(!original.is_null(), "SQLite WAL file has no I/O methods");
    // SAFETY: SQLite keeps the native VFS methods table alive for this open file.
    let mut methods = WriteFaultMethods {
        sqlite: unsafe { *original },
        fired: Cell::new(false),
    };
    methods.sqlite.xWrite = Some(fail_write);
    // SAFETY: only this connection can use this file. RestoreMethods restores the original
    // pointer before the stack-local method table dies or the transaction rolls back.
    unsafe { (*file).pMethods = ptr::from_ref(&methods).cast() };
    let _restore = RestoreMethods { file, original };
    let result = tx.execute_batch("COMMIT");
    let fired = methods.fired.get();
    if fired {
        canban_types::dst_mark!("storage.wal_vfs_write_error_fired");
    }
    Ok((result, fired))
}

/// Ask SQLite to commit using a failing WAL fsync (`SQLITE_IOERR_FSYNC`) and return its real result.
pub(super) fn commit_with_fsync_error(
    tx: &Transaction<'_>,
) -> Result<(rusqlite::Result<()>, bool)> {
    let mut file: *mut ffi::sqlite3_file = ptr::null_mut();
    // SAFETY: the connection is open and used exclusively by Store::write_inner.
    // JOURNAL_POINTER writes one sqlite3_file pointer for the connection's main WAL.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            tx.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_JOURNAL_POINTER,
            ptr::from_mut(&mut file).cast(),
        )
    };
    ensure!(
        rc == ffi::SQLITE_OK && !file.is_null(),
        "SQLite WAL file unavailable for fsync fault injection ({rc})"
    );
    // SAFETY: sqlite3_file_control returned the main pager's WAL file, which remains open
    // throughout COMMIT in WAL mode. The original table has the format defined by SQLite.
    let original = unsafe { (*file).pMethods };
    ensure!(!original.is_null(), "SQLite WAL file has no I/O methods");
    // SAFETY: SQLite keeps the native VFS methods table alive for this open file.
    let mut methods = FsyncFaultMethods {
        sqlite: unsafe { *original },
        fired: Cell::new(false),
    };
    methods.sqlite.xSync = Some(fail_sync);
    // SAFETY: only this connection can use this file. RestoreMethods restores the original
    // pointer before the stack-local method table dies or the transaction rolls back.
    unsafe { (*file).pMethods = ptr::from_ref(&methods).cast() };
    let _restore = RestoreMethods { file, original };
    let result = tx.execute_batch("COMMIT");
    let fired = methods.fired.get();
    if fired {
        canban_types::dst_mark!("storage.wal_vfs_fsync_error_fired");
    }
    Ok((result, fired))
}

/// Ask SQLite to commit with a torn/partial uncommitted WAL frame write (`SQLITE_IOERR_WRITE`)
/// that leaves partial tail bytes in `-wal` for subsequent crash-reopen WAL recovery.
pub(super) fn commit_with_torn_wal_tail(
    tx: &Transaction<'_>,
) -> Result<(rusqlite::Result<()>, bool)> {
    let mut file: *mut ffi::sqlite3_file = ptr::null_mut();
    // SAFETY: the connection is open and used exclusively by Store::write_inner.
    // JOURNAL_POINTER writes one sqlite3_file pointer for the connection's main WAL.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            tx.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_JOURNAL_POINTER,
            ptr::from_mut(&mut file).cast(),
        )
    };
    ensure!(
        rc == ffi::SQLITE_OK && !file.is_null(),
        "SQLite WAL file unavailable for torn-WAL-tail fault injection ({rc})"
    );
    // SAFETY: sqlite3_file_control returned the main pager's WAL file, which remains open
    // throughout COMMIT in WAL mode. The original table has the format defined by SQLite.
    let original = unsafe { (*file).pMethods };
    ensure!(!original.is_null(), "SQLite WAL file has no I/O methods");
    // SAFETY: SQLite keeps the native VFS methods table alive for this open file.
    let mut methods = TornWalTailMethods {
        sqlite: unsafe { *original },
        original,
        fired: Cell::new(false),
    };
    methods.sqlite.xWrite = Some(torn_wal_write);
    // SAFETY: only this connection can use this file. RestoreMethods restores the original
    // pointer before the stack-local method table dies or the transaction rolls back.
    unsafe { (*file).pMethods = ptr::from_ref(&methods).cast() };
    let _restore = RestoreMethods { file, original };
    let result = tx.execute_batch("COMMIT");
    let fired = methods.fired.get();
    if fired {
        canban_types::dst_mark!("storage.wal_vfs_torn_tail_fired");
    }
    Ok((result, fired))
}
