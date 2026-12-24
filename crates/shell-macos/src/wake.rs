//! Main-thread work that other threads hand over (a second copy asking to
//! show, a changed Chrome index) runs when they signal, not on a timer.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering};

/// `CFRunLoopSourceContext`, version 0.
#[repr(C)]
struct SourceContext {
    version: isize,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> *const c_void>,
    equal: Option<extern "C" fn(*const c_void, *const c_void) -> u8>,
    hash: Option<extern "C" fn(*const c_void) -> usize>,
    schedule: Option<extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
    cancel: Option<extern "C" fn(*mut c_void, *mut c_void, *const c_void)>,
    perform: Option<extern "C" fn(*mut c_void)>,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRunLoopSourceCreate(alloc: *const c_void, order: isize, context: *mut SourceContext) -> *mut c_void;
    fn CFRunLoopSourceSignal(source: *mut c_void);
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopWakeUp(run_loop: *mut c_void);
    static kCFRunLoopDefaultMode: *const c_void;
}

static SOURCE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// Once, on the main thread: from now on [`signal`] runs `work` there, in
/// the run loop's default mode (where the timer it replaces ran).
pub fn install(work: extern "C" fn(*mut c_void)) {
    let mut context = SourceContext {
        version: 0,
        info: null_mut(),
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(work),
    };
    unsafe {
        // The context is copied; the source lives as long as the app.
        let source = CFRunLoopSourceCreate(null(), 0, &mut context);
        if source.is_null() {
            eprintln!("[rs] could not create the main-thread wake source");
            return;
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopDefaultMode);
        SOURCE.store(source, Ordering::Release);
    }
    // Whatever was handed over before now.
    signal();
}

/// From any thread: run the main thread's work soon. Signals that arrive
/// before it runs are handled by one run. Before [`install`], nothing.
pub fn signal() {
    let source = SOURCE.load(Ordering::Acquire);
    if source.is_null() {
        return;
    }
    unsafe {
        CFRunLoopSourceSignal(source);
        CFRunLoopWakeUp(CFRunLoopGetMain());
    }
}
