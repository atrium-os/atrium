fn main() {
    use atrium_gpu::amd::{CLIENT_DEVICE_IOCTLS, CLIENT_OBJECT_IOCTLS};
    for c in CLIENT_DEVICE_IOCTLS { println!("device {c}"); }
    for c in CLIENT_OBJECT_IOCTLS { println!("object {c}"); }
}
