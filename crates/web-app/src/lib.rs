//! Canban Mobile WebUI WebAssembly entry point (`nsh-platform-web` pure-Rust runtime).

#[cfg(target_arch = "wasm32")]
nsh_platform_web::rust_app!(
    vec![
        nsh_base::registry_of([
            nsh_base::parts::core as nsh_base::parts::Part,
            nsh_base::parts::menu,
            nsh_base::parts::overlays,
            nsh_base::parts::carousel,
            nsh_base::parts::text_view,
        ]),
        canban_ui::registry(),
    ],
    canban_ui::web_root()
);

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "env")]
unsafe extern "C" {
    /// Provided by `nsh.js` (`globalThis.crypto.getRandomValues` chunked at 64 KiB).
    fn __nsh_random_fill(dest: *mut u8, len: usize) -> i32;
}

/// Custom `getrandom` backend for `wasm32-unknown-unknown` delegating to the browser CSPRNG
/// (`crypto.getRandomValues`) via `nsh.js`'s `env.__nsh_random_fill` import.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    if len == 0 {
        return Ok(());
    }
    // SAFETY: `getrandom` guarantees `dest` is valid for `len` writable bytes and `nsh.js`
    // writes `len` random bytes into linear memory before returning 0.
    let rc = unsafe { __nsh_random_fill(dest, len) };
    if rc == 0 {
        Ok(())
    } else {
        Err(getrandom::Error::UNSUPPORTED)
    }
}
