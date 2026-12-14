//! C-ABI entry points for `atrium_ksig.ko` (`klp_verify_fn_t`, `kld_verify_fn_t`,
//! and pinned boot keys).
//!
//! All unsafe pointer dereferences and static synchronization live here.
//! Callers pass C pointers whose lifetimes span the duration of each call.

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::envelope::{
    is_valid_build_id_len, is_valid_target_name, SigKind, SignedEnvelope, VerifyError,
    MAX_KEY_ID_LEN, MAX_PAYLOAD_LEN, MAX_SIG_SIZE, MAX_TARGET_NAME_LEN,
};
use crate::verify::{
    verify_parsed_envelope_ws, BootKey, VerifyWorkspace, MAX_BOOT_KEYS,
};

// FreeBSD errno constants (sys/sys/errno.h).
const OK: c_int = 0;
const EACCES: c_int = 13;
const EINVAL: c_int = 22;
const MAX_PATH_SCAN: usize = 4096;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AtriumKsigBootKey {
    pub key_id: [u8; MAX_KEY_ID_LEN],
    pub key_id_len: u16,
    pub pubkey: [u8; 65],
    pub pubkey_len: u16,
}

const _: () = assert!(core::mem::size_of::<AtriumKsigBootKey>() == 134);

struct BootKeyStore {
    keys: [Option<BootKey>; MAX_BOOT_KEYS],
    count: usize,
}

impl BootKeyStore {
    const fn empty() -> Self {
        const NONE: Option<BootKey> = None;
        Self {
            keys: [NONE; MAX_BOOT_KEYS],
            count: 0,
        }
    }
}

struct SpinMutex<T> {
    locked: AtomicBool,
    inner: UnsafeCell<T>,
}

// SAFETY: `SpinMutex` serializes all access to `inner` via `locked` with
// Acquire/Release ordering; `T` (`BootKeyStore`) is `Send`.
unsafe impl<T: Send> Sync for SpinMutex<T> {}

impl<T> SpinMutex<T> {
    const fn new(val: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            inner: UnsafeCell::new(val),
        }
    }

    fn lock(&self) -> SpinGuard<'_, T> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        SpinGuard { owner: self }
    }
}

struct SpinGuard<'a, T> {
    owner: &'a SpinMutex<T>,
}

impl<T> Drop for SpinGuard<'_, T> {
    fn drop(&mut self) {
        self.owner.locked.store(false, Ordering::Release);
    }
}

impl<T> core::ops::Deref for SpinGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: `SpinGuard` holds `owner.locked == true` exclusively.
        unsafe { &*self.owner.inner.get() }
    }
}

impl<T> core::ops::DerefMut for SpinGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `SpinGuard` holds `owner.locked == true` exclusively.
        unsafe { &mut *self.owner.inner.get() }
    }
}

static KEY_STORE: SpinMutex<BootKeyStore> = SpinMutex::new(BootKeyStore::empty());
static KEY_COUNT: AtomicUsize = AtomicUsize::new(0);

fn err_to_errno(err: VerifyError) -> c_int {
    match err {
        VerifyError::NullPointer
        | VerifyError::InvalidLength
        | VerifyError::InvalidTargetName
        | VerifyError::InvalidBuildIdLen
        | VerifyError::PayloadLenOutOfRange
        | VerifyError::TooManyKeys
        | VerifyError::DuplicateKeyId
        | VerifyError::InvalidPublicKey => EINVAL,
        _ => EACCES,
    }
}

/// Bounded `strnlen` for C `target_name` (reads at most `MAX_TARGET_NAME_LEN + 1` bytes).
unsafe fn c_target_name<'a>(ptr: *const c_char) -> Result<&'a [u8], VerifyError> {
    if ptr.is_null() {
        return Err(VerifyError::NullPointer);
    }
    let bytes = ptr.cast::<u8>();
    let mut len = 0usize;
    while len <= MAX_TARGET_NAME_LEN {
        // SAFETY: caller guarantees `ptr` is a valid NUL-terminated C string
        // (and we stop before reading past the NUL terminator).
        let b = unsafe { *bytes.add(len) };
        if b == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 || len > MAX_TARGET_NAME_LEN {
        return Err(VerifyError::InvalidTargetName);
    }
    // SAFETY: `len` bytes before NUL are readable for the call duration.
    let slice = unsafe { core::slice::from_raw_parts(bytes, len) };
    if !is_valid_target_name(slice) {
        return Err(VerifyError::InvalidTargetName);
    }
    Ok(slice)
}

/// Bounded `strnlen` + basename extraction for a C kmod path (`MAX_PATH_SCAN` bound).
unsafe fn c_kmod_basename<'a>(ptr: *const c_char) -> Result<&'a [u8], VerifyError> {
    if ptr.is_null() {
        return Err(VerifyError::NullPointer);
    }
    let bytes = ptr.cast::<u8>();
    let mut len = 0usize;
    while len < MAX_PATH_SCAN {
        // SAFETY: caller guarantees `ptr` is a valid NUL-terminated C string
        // (and we stop at the first NUL or `MAX_PATH_SCAN`).
        let b = unsafe { *bytes.add(len) };
        if b == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 || len >= MAX_PATH_SCAN {
        return Err(VerifyError::InvalidTargetName);
    }
    // SAFETY: `len` bytes before NUL are readable for the call duration.
    let path = unsafe { core::slice::from_raw_parts(bytes, len) };
    if path.last() == Some(&b'/') {
        return Err(VerifyError::InvalidTargetName);
    }
    let basename = match path.iter().rposition(|&b| b == b'/') {
        Some(pos) => &path[pos + 1..],
        None => path,
    };
    if basename == b"." || basename == b".." || basename == b".ko" || !is_valid_target_name(basename) {
        return Err(VerifyError::InvalidTargetName);
    }
    Ok(basename)
}

fn strip_ko_suffix(name: &[u8]) -> &[u8] {
    if name.len() > 3 && name.ends_with(b".ko") {
        &name[..name.len() - 3]
    } else {
        name
    }
}

fn kld_target_matches(env_target: &[u8], basename: &[u8]) -> bool {
    if env_target == b".ko" || basename == b".ko" {
        return false;
    }
    let env_stem = strip_ko_suffix(env_target);
    let base_stem = strip_ko_suffix(basename);
    !env_stem.is_empty() && !base_stem.is_empty() && env_stem == base_stem
}

unsafe fn bytes_slice<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], VerifyError> {
    if ptr.is_null() {
        return Err(VerifyError::NullPointer);
    }
    // SAFETY: caller contract — `ptr` points to `len` readable bytes.
    Ok(unsafe { core::slice::from_raw_parts(ptr, len) })
}

#[inline(never)]
fn validate_c_boot_key(raw: &AtriumKsigBootKey) -> Result<BootKey, VerifyError> {
    let id_len = raw.key_id_len as usize;
    if id_len == 0 || id_len > MAX_KEY_ID_LEN {
        return Err(VerifyError::InvalidKeyId);
    }
    if !raw.key_id[id_len..].iter().all(|&b| b == 0) {
        return Err(VerifyError::NonZeroPadding);
    }
    let pk_len = raw.pubkey_len as usize;
    if pk_len > raw.pubkey.len() {
        return Err(VerifyError::InvalidPublicKey);
    }
    if !raw.pubkey[pk_len..].iter().all(|&b| b == 0) {
        return Err(VerifyError::NonZeroPadding);
    }
    BootKey::from_sec1(&raw.key_id[..id_len], &raw.pubkey[..pk_len])
}

#[inline(never)]
fn install_boot_keys(raw_keys: &[AtriumKsigBootKey]) -> Result<(), VerifyError> {
    // Pass 1: validate every entry and check for duplicate key_ids before touching KEY_STORE.
    for i in 0..raw_keys.len() {
        let _ = validate_c_boot_key(&raw_keys[i])?;
        let id_i = &raw_keys[i].key_id[..raw_keys[i].key_id_len as usize];
        for j in 0..i {
            let id_j = &raw_keys[j].key_id[..raw_keys[j].key_id_len as usize];
            if id_i == id_j {
                return Err(VerifyError::DuplicateKeyId);
            }
        }
    }

    // Pass 2: install validated keys in place under the lock.
    let mut guard = KEY_STORE.lock();
    for slot in &mut guard.keys {
        *slot = None;
    }
    guard.count = 0;
    for (idx, raw) in raw_keys.iter().enumerate() {
        if let Ok(parsed) = validate_c_boot_key(raw) {
            guard.keys[idx] = Some(parsed);
            guard.count += 1;
        }
    }
    KEY_COUNT.store(guard.count, Ordering::Release);
    Ok(())
}

/// Replace the pinned P-256 boot key store atomically.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_ksig_set_boot_keys(
    keys: *const AtriumKsigBootKey,
    count: usize,
) -> c_int {
    if count > MAX_BOOT_KEYS {
        return EINVAL;
    }
    if count > 0 && keys.is_null() {
        return EINVAL;
    }
    let raw_keys = if count == 0 {
        &[]
    } else {
        // SAFETY: caller contract — `keys` is non-null (checked above), aligned for
        // `AtriumKsigBootKey`, and points to `count` readable entries for the call.
        unsafe { core::slice::from_raw_parts(keys, count) }
    };

    match install_boot_keys(raw_keys) {
        Ok(()) => OK,
        Err(_) => EINVAL,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn atrium_ksig_boot_key_count() -> usize {
    KEY_COUNT.load(Ordering::Acquire)
}

#[unsafe(no_mangle)]
pub extern "C" fn atrium_ksig_workspace_size() -> usize {
    core::mem::size_of::<VerifyWorkspace>()
}

#[unsafe(no_mangle)]
pub extern "C" fn atrium_ksig_workspace_align() -> usize {
    core::mem::align_of::<VerifyWorkspace>()
}

#[inline(never)]
fn lookup_verifying_key_into(key_id: &[u8], ws: &mut VerifyWorkspace) -> Result<(), VerifyError> {
    let guard = KEY_STORE.lock();
    if guard.count == 0 {
        return Err(VerifyError::NoTrustedKeys);
    }
    for slot in &guard.keys[..guard.count] {
        if let Some(k) = slot {
            if k.key_id() == key_id {
                ws.vk = *k.verifying_key();
                return Ok(());
            }
        }
    }
    Err(VerifyError::UnknownKeyId)
}

#[inline(never)]
fn verify_inner_ws(
    expected_kind: SigKind,
    payload: &[u8],
    sig: &[u8],
    target_or_base: &[u8],
    target_build_id: &[u8],
    min_epoch: u64,
    ws: &mut VerifyWorkspace,
) -> Result<u64, VerifyError> {
    let env = SignedEnvelope::parse(sig)?;
    if env.kind != expected_kind {
        return Err(VerifyError::KindMismatch);
    }
    let target_ok = match expected_kind {
        SigKind::Klp => env.target_name == target_or_base,
        SigKind::Kmod => kld_target_matches(env.target_name, target_or_base),
    };
    if !target_ok {
        return Err(VerifyError::TargetMismatch);
    }
    if env.target_build_id != target_build_id {
        return Err(VerifyError::BuildIdMismatch);
    }
    let epoch_ok = match expected_kind {
        SigKind::Klp => env.patch_epoch > min_epoch,
        SigKind::Kmod => env.patch_epoch >= min_epoch,
    };
    if !epoch_ok {
        return Err(VerifyError::EpochReplay);
    }
    if env.payload_len != payload.len() as u64 {
        return Err(VerifyError::PayloadLenMismatch);
    }
    lookup_verifying_key_into(env.key_id, ws)?;
    let vk = ws.vk;
    verify_parsed_envelope_ws(payload, &env, &vk, ws)
}

unsafe fn verify_ws_common(
    expected_kind: SigKind,
    payload: *const u8,
    payload_len: usize,
    sig: *const u8,
    sig_len: usize,
    target_cstr: *const c_char,
    target_build_id: *const u8,
    build_id_len: usize,
    min_epoch: u64,
    out_epoch: *mut u64,
    ws_ptr: *mut c_void,
    ws_len: usize,
) -> c_int {
    if out_epoch.is_null() {
        return EINVAL;
    }
    // SAFETY: caller contract — `out_epoch` is writable.
    unsafe { *out_epoch = 0 };

    if ws_ptr.is_null()
        || ws_len < core::mem::size_of::<VerifyWorkspace>()
        || (ws_ptr as usize) % core::mem::align_of::<VerifyWorkspace>() != 0
    {
        return EINVAL;
    }

    if payload_len == 0 || (payload_len as u64) > MAX_PAYLOAD_LEN {
        return EINVAL;
    }
    if sig_len == 0 || sig_len > MAX_SIG_SIZE {
        return EINVAL;
    }
    if !is_valid_build_id_len(build_id_len) {
        return EINVAL;
    }

    // SAFETY: caller contract — `payload` is NULL or points to `payload_len` readable bytes.
    let Ok(payload_slice) = (unsafe { bytes_slice(payload, payload_len) }) else {
        return EINVAL;
    };
    // SAFETY: caller contract — `sig` is NULL or points to `sig_len` readable bytes.
    let Ok(sig_slice) = (unsafe { bytes_slice(sig, sig_len) }) else {
        return EINVAL;
    };
    let name_res = match expected_kind {
        // SAFETY: caller contract — `target_cstr` is NULL or a NUL-terminated C string.
        SigKind::Klp => unsafe { c_target_name(target_cstr) },
        // SAFETY: caller contract — `target_cstr` is NULL or a NUL-terminated C path string.
        SigKind::Kmod => unsafe { c_kmod_basename(target_cstr) },
    };
    let Ok(name_slice) = name_res else {
        return EINVAL;
    };
    // SAFETY: caller contract — `target_build_id` is NULL or points to `build_id_len` readable bytes.
    let Ok(build_id_slice) = (unsafe { bytes_slice(target_build_id, build_id_len) }) else {
        return EINVAL;
    };

    // SAFETY: `ws_ptr` is non-null, properly aligned, and at least `size_of::<VerifyWorkspace>()`
    // writable bytes; initialized in place before borrowing `&mut`.
    let ws_uninit = unsafe { &mut *ws_ptr.cast::<core::mem::MaybeUninit<VerifyWorkspace>>() };
    VerifyWorkspace::init_at(ws_uninit);
    // SAFETY: `init_at` initialized every field of `VerifyWorkspace`.
    let ws = unsafe { ws_uninit.assume_init_mut() };

    let res = verify_inner_ws(
        expected_kind,
        payload_slice,
        sig_slice,
        name_slice,
        build_id_slice,
        min_epoch,
        ws,
    );
    ws.scrub();

    match res {
        Ok(epoch) => {
            // SAFETY: checked non-null above.
            unsafe { *out_epoch = epoch };
            OK
        }
        Err(e) => err_to_errno(e),
    }
}

/// C-ABI entry point for KLP using a caller-supplied (heap-allocated) workspace.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_ksig_verify_klp_ws(
    elf: *const u8,
    elf_len: usize,
    sig: *const u8,
    sig_len: usize,
    target_name: *const c_char,
    target_build_id: *const u8,
    build_id_len: usize,
    min_epoch: u64,
    out_epoch: *mut u64,
    ws_ptr: *mut c_void,
    ws_len: usize,
) -> c_int {
    // SAFETY: forwards the C-ABI caller contract for all input, output, and workspace pointers.
    unsafe {
        verify_ws_common(
            SigKind::Klp,
            elf,
            elf_len,
            sig,
            sig_len,
            target_name,
            target_build_id,
            build_id_len,
            min_epoch,
            out_epoch,
            ws_ptr,
            ws_len,
        )
    }
}

/// C-ABI `klp_verify_fn_t` entry point registered with `kern_klp.c`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_ksig_verify_klp(
    elf: *const u8,
    elf_len: usize,
    sig: *const u8,
    sig_len: usize,
    target_name: *const c_char,
    target_build_id: *const u8,
    build_id_len: usize,
    min_epoch: u64,
    out_epoch: *mut u64,
) -> c_int {
    let mut ws = VerifyWorkspace::new();
    let ws_ptr = (&mut ws as *mut VerifyWorkspace).cast::<c_void>();
    // SAFETY: forwards caller contract with a valid stack-allocated `VerifyWorkspace`
    // (kernel callers on 16 KiB stacks should prefer `atrium_ksig_verify_klp_ws` with heap workspace).
    unsafe {
        atrium_ksig_verify_klp_ws(
            elf,
            elf_len,
            sig,
            sig_len,
            target_name,
            target_build_id,
            build_id_len,
            min_epoch,
            out_epoch,
            ws_ptr,
            core::mem::size_of::<VerifyWorkspace>(),
        )
    }
}

/// C-ABI entry point for KLD (`.ko`, `kind = KMOD`) using a caller-supplied (heap-allocated) workspace.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_ksig_verify_kld_ws(
    path: *const c_char,
    ko_bytes: *const u8,
    ko_len: usize,
    sig_bytes: *const u8,
    sig_len: usize,
    ko_build_id: *const u8,
    build_id_len: usize,
    min_epoch: u64,
    out_epoch: *mut u64,
    ws_ptr: *mut c_void,
    ws_len: usize,
) -> c_int {
    // SAFETY: forwards the C-ABI caller contract for all input, output, and workspace pointers.
    unsafe {
        verify_ws_common(
            SigKind::Kmod,
            ko_bytes,
            ko_len,
            sig_bytes,
            sig_len,
            path,
            ko_build_id,
            build_id_len,
            min_epoch,
            out_epoch,
            ws_ptr,
            ws_len,
        )
    }
}

/// C-ABI `kld_verify_fn_t` entry point registered with `kern_linker.c`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn atrium_ksig_verify_kld(
    path: *const c_char,
    ko_bytes: *const u8,
    ko_len: usize,
    sig_bytes: *const u8,
    sig_len: usize,
    ko_build_id: *const u8,
    build_id_len: usize,
    min_epoch: u64,
    out_epoch: *mut u64,
) -> c_int {
    let mut ws = VerifyWorkspace::new();
    let ws_ptr = (&mut ws as *mut VerifyWorkspace).cast::<c_void>();
    // SAFETY: forwards caller contract with a valid stack-allocated `VerifyWorkspace`
    // (kernel callers on 16 KiB stacks should prefer `atrium_ksig_verify_kld_ws` with heap workspace).
    unsafe {
        atrium_ksig_verify_kld_ws(
            path,
            ko_bytes,
            ko_len,
            sig_bytes,
            sig_len,
            ko_build_id,
            build_id_len,
            min_epoch,
            out_epoch,
            ws_ptr,
            core::mem::size_of::<VerifyWorkspace>(),
        )
    }
}
