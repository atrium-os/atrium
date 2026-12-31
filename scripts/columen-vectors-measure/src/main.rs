//! What saving and loading the vector registers costs on a processor,
//! and what hashing with them gains (docs/spec/columen-vectors.md §4).
//! For a processor with AVX-512, as a program of the host's:
//! cargo run --release, on one quiet core (taskset -c N), three times.
#![allow(clippy::all)]
use sha2::Digest;
use std::arch::asm;
use std::arch::x86_64::*;
use std::hint::black_box;
fn t() -> u64 {
    unsafe {
        _mm_lfence();
        let r = _rdtsc();
        _mm_lfence();
        r
    }
}
fn med(mut f: impl FnMut()) -> u64 {
    let mut v: Vec<u64> = (0..2001)
        .map(|_| {
            let a = t();
            f();
            t() - a
        })
        .collect();
    v.sort();
    v[1000]
}
#[repr(align(64))]
struct A([u8; 16384]);
fn main() {
    let b = vec![7u8; 65536];
    let n = |x: u64| x as f64 / 65536.0;
    let mut v: Vec<u64>;
    macro_rules! m {
        ($n:expr,$e:expr) => {
            v = (0..41)
                .map(|_| {
                    let a = t();
                    black_box($e);
                    t() - a
                })
                .collect();
            v.sort();
            println!("{:34} {:.2} counts/byte", $n, n(v[20]));
        };
    }
    m!("blake3 ours", ours_blake3::hash(black_box(&b)));
    m!("blake3 crate, best", blake3::hash(black_box(&b)));
    m!("sha256 ours", ours_sha::Sha256::of(black_box(&b)));
    m!(
        "sha256 crate (SHA instructions)",
        sha2::Sha256::digest(black_box(&b))
    );
    let mask: u64 = 0xe7;
    let mut a = A([0; 16384]);
    let mut c = A([0; 16384]);
    let p = a.0.as_mut_ptr();
    let q = c.0.as_mut_ptr();
    let base = med(|| {});
    // everything in one asm: init, dirty, save, load
    macro_rules! x{($n:expr,$d:expr)=>{unsafe{
   let run=|save:bool|{ med(||{ let (lo,hi)=(mask as u32,0u32); let _=&p;
     // bring to init first
     asm!("vzeroall","vpxorq zmm16,zmm16,zmm16", "fninit", "xsavec64 [{q}]","mov qword ptr [{q}+512],0","xrstor64 [{q}]",$d, "test {s:e},{s:e}","jz 2f","xsavec64 [{p}]","2:",p=in(reg)p,q=in(reg)q,s=in(reg)save as u32,in("eax")lo,in("edx")hi,out("ymm0")_,out("ymm1")_,out("zmm16")_,out("k1")_,out("k2")_,out("k3")_,out("k4")_,out("k5")_,out("k6")_,out("k7")_,clobber_abi("sysv64")); })};
   let s=run(true)-run(false);
   let l=med(||{asm!("xrstor64 [{p}]",p=in(reg)p,in("eax")mask as u32,in("edx")0,clobber_abi("sysv64"))})-base;
   println!("{:34} save {s} load {l} counts, xstate_bv {:#x}",$n,*(p.add(512) as *const u64));}}}
    x!("nothing used", "nop");
    x!("SSE used", "pcmpeqd xmm1,xmm1");
    x!("AVX used", "vpcmpeqd ymm1,ymm1,ymm1");
    x!(
        "AVX-512 used",
        "vpternlogd zmm16,zmm16,zmm16,0xff\nkxnorq k1,k1,k1\nvpternlogd zmm1,zmm1,zmm1,0xff"
    );
    println!("AVX used, then vzeroupper:");
    x!("  ", "vpcmpeqd ymm1,ymm1,ymm1\nvzeroupper");
    x!(
        "AVX used, then vzeroall",
        "vpcmpeqd ymm1,ymm1,ymm1\nvzeroall"
    );
}
