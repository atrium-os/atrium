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

/// `build`, then `run` over [`input`], `words` results a lane; unoptimised
/// and optimised must agree.
fn outputs(m: &atrium_spv_ir::Module, words: usize) -> Result<Vec<u32>, atrium_gir::build::BuildError> {
    let mut gir = atrium_gir::build::build(m, 0)?;
    let mut all = vec![];
    for optimise in [false, true] {
        if optimise {
            atrium_gir::passes::optimize(&mut gir);
        }
        atrium_gir::verify::verify(&gir).unwrap();
        let bytes: Vec<u8> = input().iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut b: Buffers = Buffers::from([((0, 0), bytes), ((0, 1), vec![0xff; 64 * 4 * words])]);
        interp::run(&gir, [1, 1, 1], &mut b).unwrap();
        all.push(b[&(0, 1)].chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect::<Vec<u32>>());
    }
    assert_eq!(all[0], all[1], "optimised against not");
    Ok(all.remove(0))
}

fn k(a: &[u32], id: u32) -> u32 {
    let mut s = 0;
    for i in 0..6 {
        match a[((id + i) % 64) as usize] % 7 {
            0 => return s * 7 + i,
            1 => return s * 11 + i + 500,
            2 => s += 3,
            _ => s += 5,
        }
        s += i;
    }
    s + 2000
}

/// Two arms of a switch leave to the same place and two meet after it, in
/// a loop and outside one.
#[test]
fn arms_that_leave_beside_arms_that_meet() {
    let m = atrium_spv_frontend::translate(&shader("branch_merge.comp.spv")).unwrap();
    let a = input();
    let got = outputs(&m, 2).unwrap();
    for id in 0..64u32 {
        let main = match a[id as usize] % 4 {
            0 => 9,
            1 => 8,
            2 => 40 + id,
            _ => 60 + id,
        };
        assert_eq!(got[id as usize * 2..][..2], [k(&a, id), main], "lane {id}");
    }
    let left = (0..64).filter(|&id| got[id * 2] < 2000).count();
    assert!(left > 0 && left < 64, "{left} of 64 lanes return early");
}

/// Two pairs of arms that meet apart: refused, or right in every lane.
#[test]
fn two_merges_are_refused_or_right() {
    let a = input();
    let plain = |id: u32| match a[id as usize] % 4 {
        0 => 11,
        1 => 10,
        2 => 23,
        _ => 20,
    };
    let looped = |id: u32| {
        let mut s = 0;
        for i in 0..6 {
            match a[((id + i) % 64) as usize] % 5 {
                0 => s += 3,
                1 => s += 2,
                2 => return (s + 3) * 5 + i,
                3 => return s * 5 + i,
                _ => s += 4,
            }
            s += i;
        }
        s + 1000
    };
    for (name, want) in [
        ("two_merges.comp.spv", (0..64).map(plain).collect::<Vec<u32>>()),
        ("two_merges_loop.comp.spv", (0..64).map(looped).collect()),
    ] {
        let m = atrium_spv_frontend::translate(&shader(name)).unwrap();
        match outputs(&m, 1) {
            Ok(got) => assert_eq!(got, want, "{name}: compiled wrong"),
            Err(e) => println!("{name}: refused: {e:?}"),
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
