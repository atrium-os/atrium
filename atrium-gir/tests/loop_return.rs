//! A `return` inside a loop of an inlined function: the inliner turns it
//! into a branch out of the loop to the code after the call, a second
//! loop exit. The builder used to take that code for the loop's body and
//! refuse it ("reached on two structured paths"). Results are checked
//! lane by lane against the same functions in Rust, with lanes leaving by
//! different exits in one wave.

use atrium_gir::interp::{self, run_graphics, Buffers, Invocation};

fn shader(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/shaders/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn input() -> Vec<u32> {
    let mut x = 0x2545_f491u32;
    (0..64)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x % 40
        })
        .collect()
}

fn f(a: &[u32], id: u32) -> u32 {
    let mut acc = 0;
    for i in 0..8 {
        acc += a[((id + i) % 64) as usize];
        if acc > 100 {
            return acc * 2 + i;
        }
    }
    acc + 7
}

fn g(a: &[u32], id: u32) -> u32 {
    let mut s = 0;
    for i in 0..4 {
        for j in 0..4 {
            s += a[((id * 3 + i * 4 + j) % 64) as usize];
            if s > 60 && j == 2 {
                return s * 10 + i * 4 + j;
            }
        }
        s += 1;
    }
    s
}

fn h(a: &[u32], id: u32) -> u32 {
    let mut s = 0;
    for i in 0..6 {
        match a[((id + i) % 64) as usize] % 4 {
            0 => s += 1,
            1 => return s * 100 + i,
            2 => s += 3,
            _ => s += 5,
        }
    }
    s + 1000
}

#[test]
fn returns_from_loops_compute() {
    let m = atrium_spv_frontend::translate(&shader("loop_return.comp.spv")).unwrap();
    let mut gir = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::verify::verify(&gir).unwrap();
    let a = input();
    let mut want = vec![];
    for id in 0..64 {
        let (x, y, z) = (f(&a, id), g(&a, id), h(&a, id));
        want.extend([x, y, z, x + y + z]);
    }
    // Both exits taken by some lanes of the wave, for every function.
    let fe = (0..64u32).filter(|&id| { let mut acc = 0; (0..8).any(|i| { acc += a[((id + i) % 64) as usize]; acc > 100 }) }).count();
    let he = (0..64usize).filter(|&id| want[id * 4 + 2] < 1000).count();
    assert!(fe > 0 && fe < 64, "f: {fe} of 64 lanes return early");
    assert!(he > 0 && he < 64, "h: {he} of 64 lanes return early");

    for optimise in [false, true] {
        if optimise {
            atrium_gir::passes::optimize(&mut gir);
            atrium_gir::verify::verify(&gir).unwrap();
        }
        let bytes: Vec<u8> = a.iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut b: Buffers = Buffers::from([((0, 0), bytes), ((0, 1), vec![0xff; 64 * 16])]);
        interp::run(&gir, [1, 1, 1], &mut b).unwrap();
        let got: Vec<u32> = b[&(0, 1)].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        for id in 0..64 {
            assert_eq!(&got[id * 4..id * 4 + 4], &want[id * 4..id * 4 + 4], "lane {id} (optimised: {optimise})");
        }
    }
}

/// Ludus's reproducer (scene.frag's `unhidden`): o = f(a.x), where f
/// returns a[i] * 2 for the first a[i] > x, else 1.
#[test]
fn return_in_loop_fragment() {
    let opts = atrium_spv_frontend::Options { native_subgroups: true, builtin_blocks: true, ..Default::default() };
    let m = atrium_spv_frontend::translate_with_options(&shader("return_in_loop.frag.spv"), &opts).unwrap();
    let mut gir = atrium_gir::build::build(&m, 0).unwrap();
    atrium_gir::passes::optimize(&mut gir);
    atrium_gir::verify::verify(&gir).unwrap();
    let cases: [[f32; 4]; 4] = [[1.0, 0.5, 3.0, 2.0], [5.0, 1.0, 2.0, 3.0], [0.0, 0.0, 0.0, 0.0], [2.0, 2.0, 2.5, 9.0]];
    let invs: Vec<Invocation> =
        cases.iter().map(|c| Invocation { inputs: vec![c.iter().map(|x| x.to_bits()).collect()], ..Default::default() }).collect();
    let out = run_graphics(&gir, &invs, &mut Buffers::new()).unwrap();
    for (c, o) in cases.iter().zip(&out) {
        let want = c.iter().find(|v| **v > c[0]).map_or(1.0, |v| v * 2.0);
        let got: Vec<f32> = o.iter().map(|b| f32::from_bits(*b)).collect();
        assert_eq!(got, vec![want; 4], "a = {c:?}");
    }
}
