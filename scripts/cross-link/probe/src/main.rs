//! Loads the probe library named on the command line and prints how many environment
//! entries the library sees beside how many the program has.
//!
//!   crosslink-probe ./libcrosslinkprobe.so
//!   library: 7 program: 7

use std::ffi::{c_char, c_int, c_void, CString};

extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}
const RTLD_NOW: c_int = 2;

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: crosslink-probe <libcrosslinkprobe.so>");
        std::process::exit(2);
    };
    let Ok(cpath) = CString::new(path.clone()) else {
        eprintln!("bad path");
        std::process::exit(2);
    };
    // SAFETY: both strings are valid and null-terminated for the calls.
    let f = unsafe {
        let h = dlopen(cpath.as_ptr(), RTLD_NOW);
        if h.is_null() {
            let why = dlerror();
            let why = if why.is_null() { "".into() } else { std::ffi::CStr::from_ptr(why).to_string_lossy() };
            eprintln!("cannot load {path}: {why}");
            std::process::exit(2);
        }
        dlsym(h, c"crosslink_probe_environ_count".as_ptr())
    };
    if f.is_null() {
        eprintln!("{path} has no crosslink_probe_environ_count");
        std::process::exit(2);
    }
    // SAFETY: the symbol is the library's `extern "C" fn() -> i32` of that name.
    let count: extern "C" fn() -> i32 = unsafe { std::mem::transmute(f) };
    let lib = count();
    let prog = std::env::vars_os().count();
    println!("library: {lib} program: {prog}");
    std::process::exit(if lib >= 0 && lib as usize == prog { 0 } else { 1 });
}
