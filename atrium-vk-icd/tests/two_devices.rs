//! Two devices of one instance share the instance's one host connection,
//! so the ids they hand out must not repeat: otherwise one device's
//! teardown destroys the other's objects of the same id.

mod common;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct_gpu_host::{Backend, Listener, Tier2Backend, Tier2Registry};
use atrium_spv_loader::LoaderConfig;
use atrium_vk_icd::{
    vkCreateDevice, vkCreateInstance, vkCreatePipelineLayout, vkDestroyDevice,
    vkDestroyInstance, vkEnumeratePhysicalDevices,
};
use tempfile::TempDir;

use common::{locate_compile_binary, tmp_socket, EnvLock, VkDevice, VkInstance, VkPhysicalDevice};

fn layout(device: VkDevice) -> u64 {
    let mut handle = 0u64;
    // SAFETY: `device` is live; the create info is ignored by this ICD.
    let r = unsafe { vkCreatePipelineLayout(device, std::ptr::null(), std::ptr::null(), &mut handle) };
    assert_eq!(r, 0, "vkCreatePipelineLayout");
    handle
}

#[test]
fn two_devices_of_one_instance_never_share_an_id() {
    let sock = tmp_socket("two_devices");
    let cache = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend: Arc<dyn Backend> = Arc::new(Tier2Backend::new(registry.clone()));
    let listener = Listener::bind(&sock, backend).unwrap().with_tier2_registry(registry);
    thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));
    let _env = EnvLock::set(&sock);

    let mut instance: VkInstance = std::ptr::null_mut();
    // SAFETY: plain out-pointer calls into the ICD's C ABI.
    unsafe { vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance); }
    let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
    let mut count = 1u32;
    // SAFETY: as above.
    unsafe { vkEnumeratePhysicalDevices(instance, &mut count, pds.as_mut_ptr()); }
    let mut first: VkDevice = std::ptr::null_mut();
    let mut second: VkDevice = std::ptr::null_mut();
    // SAFETY: as above.
    unsafe {
        vkCreateDevice(pds[0], std::ptr::null(), std::ptr::null(), &mut first);
        vkCreateDevice(pds[0], std::ptr::null(), std::ptr::null(), &mut second);
    }
    assert!(!first.is_null() && !second.is_null());

    let mut seen = std::collections::HashSet::new();
    for _ in 0..4 {
        assert!(seen.insert(layout(first)), "the first device repeated an id");
        assert!(seen.insert(layout(second)), "the second device took an id the first holds");
    }
    // SAFETY: both devices and the instance are live and no longer used.
    unsafe {
        vkDestroyDevice(second, std::ptr::null());
        // A device made after another one went keeps counting.
        vkCreateDevice(pds[0], std::ptr::null(), std::ptr::null(), &mut second);
    }
    assert!(seen.insert(layout(second)), "a new device reused an id");
    // SAFETY: as above.
    unsafe {
        vkDestroyDevice(second, std::ptr::null());
        vkDestroyDevice(first, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
}
