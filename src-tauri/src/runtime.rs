//! The async runtime Tauri runs commands on: Tauri's default (multi-threaded Tokio) plus, on
//! macOS, an autorelease pool on every runtime thread that is drained whenever the thread goes
//! idle.
//!
//! Why: an async command's response is handed to WebKit (wry's `WKURLSchemeTask` responder) on
//! the Tokio thread that finished the command. Objects autoreleased there (the response's
//! `NSData`, which owns the bytes) are only freed when that thread's pool drains, and Tokio
//! worker threads never exit, so without this every binary response leaked: a full-screen frame
//! (tens of MB) per capture from `overlay_frame`, plus every decoded wallpaper.

/// Installs the runtime. Must run before anything uses `tauri::async_runtime`.
pub fn install() {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    #[cfg(target_os = "macos")]
    builder
        .on_thread_start(pool::push)
        .on_thread_park(pool::drain)
        .on_thread_stop(pool::pop);
    match builder.build() {
        Ok(runtime) => {
            tauri::async_runtime::set(runtime.handle().clone());
            // Lives for the rest of the process, like Tauri's own default runtime.
            std::mem::forget(runtime);
        }
        // Tauri falls back to its default runtime.
        Err(err) => eprintln!("custom async runtime unavailable: {err}"),
    }
}

#[cfg(target_os = "macos")]
mod pool {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::ptr;

    use objc2::ffi::{objc_autoreleasePoolPop, objc_autoreleasePoolPush};

    thread_local! {
        /// The pool pushed for this runtime thread, if any.
        static POOL: Cell<*mut c_void> = const { Cell::new(ptr::null_mut()) };
    }

    pub fn push() {
        // SAFETY: pushing a pool is always allowed; it is popped on this same thread.
        POOL.with(|p| p.set(unsafe { objc_autoreleasePoolPush() }));
    }

    pub fn pop() {
        POOL.with(|p| {
            let pool = p.replace(ptr::null_mut());
            if !pool.is_null() {
                // SAFETY: `pool` was pushed on this thread and, since the runtime only polls
                // tasks between these hooks, is the innermost pool still open.
                unsafe { objc_autoreleasePoolPop(pool) };
            }
        });
    }

    /// The thread is about to idle: free what its tasks autoreleased, then open a fresh pool.
    pub fn drain() {
        pop();
        push();
    }
}
