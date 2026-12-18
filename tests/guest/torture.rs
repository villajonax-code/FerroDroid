// CPU/libc torture test: deterministic output compared against a reference.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, mpsc};

fn fib(n: u64) -> u64 { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }

#[inline(never)]
fn simd_sum(v: &[f32]) -> f32 { v.iter().sum() }
#[inline(never)]
fn simd_dot(a: &[f32], b: &[f32]) -> f32 { a.iter().zip(b).map(|(x, y)| x * y).sum() }
#[inline(never)]
fn bytes_max(v: &[u8]) -> u8 { *v.iter().max().unwrap() }
#[inline(never)]
fn i16_add(a: &mut [i16], b: &[i16]) { for (x, y) in a.iter_mut().zip(b) { *x = x.wrapping_add(*y).max(-1000).min(1000); } }
#[inline(never)]
fn u32_mix(v: &mut [u32]) { for x in v.iter_mut() { *x = (*x ^ (*x >> 7)).wrapping_mul(0x9E3779B1).rotate_left(5); } }

fn main() {
    println!("fib(25)={}", fib(25));
    let mut x: u64 = 0x1234_5678_9abc_def0;
    let mut acc = 0u64;
    for i in 0..10000u64 {
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        acc = acc.wrapping_add(x.rotate_left((i % 64) as u32)).wrapping_mul(3);
        acc ^= (x as u128 * acc as u128 >> 64) as u64;
        if i % 3 == 0 { acc = acc.wrapping_sub(x / (i | 1)); }
        acc = acc.wrapping_add((x as i64 / -((i as i64) | 1)) as u64);
        acc ^= (x.leading_zeros() + x.trailing_zeros() + x.count_ones()) as u64;
        acc = acc.wrapping_add(x.swap_bytes() ^ x.reverse_bits());
    }
    println!("int mix {acc:x}");
    let mut f = 0.0f64; let mut g = 1.0f32;
    for i in 1..2000 {
        let fi = i as f64;
        f += fi.sqrt().sin() * fi.ln() / (fi + 0.5).cos().abs().max(0.1);
        g = (g * 1.0001 + (i as f32).sqrt().floor()).fract() + g.mul_add(0.5, 0.25).round();
        f += (fi * 1.7).powf(0.33) - (fi / 7.0).exp().min(1e6).trunc();
    }
    println!("float {f:.9e} {g:.6} {} {}", (f as i32), (-3.7f64 as u8));
    println!("fmt {:?} {:e} {:.3} {} {}", 1.0f64/3.0, 6.02e23f64, f32::MAX, f64::NAN, -0.0f32);
    println!("parse {} {}", "3.14159".parse::<f64>().unwrap() * 2.0, "-12345678901".parse::<i64>().unwrap());
    let v: Vec<f32> = (0..1003).map(|i| (i as f32 * 0.37).sin()).collect();
    let w: Vec<f32> = (0..1003).map(|i| (i as f32 * 0.11).cos()).collect();
    println!("simd sum {:.4} dot {:.4}", simd_sum(&v), simd_dot(&v, &w));
    let bytes: Vec<u8> = (0..999u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect();
    println!("bytes max {}", bytes_max(&bytes));
    let mut a16: Vec<i16> = (0..517).map(|i| (i * 37 % 2000 - 1000) as i16).collect();
    let b16: Vec<i16> = (0..517).map(|i| (i * 91 % 700 - 350) as i16).collect();
    i16_add(&mut a16, &b16);
    println!("i16 {}", a16.iter().map(|&x| x as i64).sum::<i64>());
    let mut u: Vec<u32> = (0..777).collect(); u32_mix(&mut u);
    println!("u32 {:x}", u.iter().fold(0u32, |a, &b| a.wrapping_add(b)));
    let mut words: Vec<String> = (0..300).map(|i| format!("w{:05}", (i * 7919) % 1000)).collect();
    words.sort(); words.dedup();
    println!("words {} {} {}", words.len(), words[0], words[words.len() - 1]);
    let mut hm: HashMap<String, usize> = HashMap::new();
    for w in &words { *hm.entry(w[..3].to_string()).or_default() += 1; }
    let bt: BTreeMap<_, _> = hm.into_iter().collect();
    println!("map {:?}", bt.iter().take(4).collect::<Vec<_>>());
    let total = Arc::new(Mutex::new(0u64));
    let (tx, rx) = mpsc::channel();
    let mut hs = vec![];
    for t in 0..4u64 {
        let total = total.clone(); let tx = tx.clone();
        hs.push(std::thread::spawn(move || {
            let mut s = 0u64;
            for i in 0..20000u64 { s = s.wrapping_add(i * i * (t + 1)); if i % 5000 == 0 { *total.lock().unwrap() += 1; } }
            tx.send(s).unwrap();
            s
        }));
    }
    drop(tx);
    let joined: u64 = hs.into_iter().map(|h| h.join().unwrap()).sum();
    let recv: u64 = rx.iter().sum();
    println!("threads {} {} {}", joined, recv, *total.lock().unwrap());
    let big: i128 = (-170141183460469231731687303715884105728i128) / 3 + 7;
    println!("i128 {} {}", big, (big as u128).leading_zeros());
    let s = "héllo wörld ñ";
    println!("utf8 {} {} {}", s.to_uppercase(), s.chars().rev().collect::<String>(), s.len());
    let r = std::panic::catch_unwind(|| { let v: Vec<i32> = vec![]; v[0] });
    println!("panic caught {}", r.is_err());
    let t0 = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(5));
    println!("sleep ok {}", t0.elapsed().as_millis() >= 5);
}
