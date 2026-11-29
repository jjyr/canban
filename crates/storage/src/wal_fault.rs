//! Connection-scoped fault injection at the SQLite WAL file boundary.

use anyhow::{Result, ensure};
use rusqlite::{Transaction, ffi};
use std::{cell::Cell, ffi::c_void, ptr};

#[repr(C)]
struct WriteFaultMethods {
    sqlite: ffi::sqlite3_io_methods,
    fired: Cell<bool>,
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

/// Ask SQLite to commit using a failing WAL write and return its real result.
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
    Ok((result, methods.fired.get()))
}
