//! Floating point and Advanced SIMD (NEON) instructions.

use super::{bits, class, mask, sext, Cpu, Exit};
use crate::mem::Mem;

#[inline(always)]
fn lane(v: u128, es: u32, idx: u32) -> u64 {
    ((v >> (idx * es)) as u64) & mask(es)
}
#[inline(always)]
fn set_lane(v: &mut u128, es: u32, idx: u32, x: u64) {
    let m = (mask(es) as u128) << (idx * es);
    *v = (*v & !m) | (((x & mask(es)) as u128) << (idx * es));
}
#[inline(always)]
fn trunc_q(v: u128, q: bool) -> u128 {
    if q {
        v
    } else {
        v & (u64::MAX as u128)
    }
}

fn f16_to_f32(h: u16) -> f32 {
    let s = ((h >> 15) as u32) << 31;
    let e = ((h >> 10) & 0x1f) as u32;
    let m = (h & 0x3ff) as u32;
    let bits = if e == 0 {
        if m == 0 {
            s
        } else {
            // subnormal
            let mut e2 = 127 - 15 + 1;
            let mut m2 = m;
            while m2 & 0x400 == 0 {
                m2 <<= 1;
                e2 -= 1;
            }
            s | ((e2 as u32) << 23) | ((m2 & 0x3ff) << 13)
        }
    } else if e == 31 {
        s | 0x7f80_0000 | (m << 13)
    } else {
        s | ((e + 127 - 15) << 23) | (m << 13)
    };
    f32::from_bits(bits)
}

fn f32_to_f16(f: f32) -> u16 {
    let x = f.to_bits();
    let s = ((x >> 16) & 0x8000) as u16;
    let e = ((x >> 23) & 0xff) as i32;
    let m = x & 0x7f_ffff;
    if e == 255 {
        return s | 0x7c00 | if m != 0 { 0x200 } else { 0 };
    }
    let e2 = e - 127 + 15;
    if e2 >= 31 {
        return s | 0x7c00;
    }
    if e2 <= 0 {
        if e2 < -10 {
            return s;
        }
        let m = m | 0x80_0000;
        let shift = (14 - e2) as u32;
        let half = 1u32 << (shift - 1);
        let mut r = m >> shift;
        let rem = m & ((1 << shift) - 1);
        if rem > half || (rem == half && r & 1 == 1) {
            r += 1;
        }
        return s | r as u16;
    }
    let mut r = ((e2 as u32) << 10) | (m >> 13);
    let rem = m & 0x1fff;
    if rem > 0x1000 || (rem == 0x1000 && r & 1 == 1) {
        r += 1;
    }
    s | r as u16
}

fn vfp_expand_imm(imm8: u32) -> f64 {
    let s = imm8 >> 7 & 1;
    let b6 = imm8 >> 6 & 1;
    let e54 = (imm8 >> 4 & 3) as i32;
    let m = (imm8 & 15) as f64;
    let e = if b6 == 0 { 1 + e54 } else { -3 + e54 };
    let v = (16.0 + m) / 16.0 * 2f64.powi(e);
    if s == 1 {
        -v
    } else {
        v
    }
}

fn adv_simd_expand_imm(op: u32, cmode: u32, imm8: u32) -> u64 {
    let i = imm8 as u64;
    let rep32 = |x: u64| x | (x << 32);
    let rep16 = |x: u64| {
        let y = x | (x << 16);
        y | (y << 32)
    };
    match cmode >> 1 {
        0 => rep32(i),
        1 => rep32(i << 8),
        2 => rep32(i << 16),
        3 => rep32(i << 24),
        4 => rep16(i),
        5 => rep16(i << 8),
        6 => {
            if cmode & 1 == 0 {
                rep32((i << 8) | 0xff)
            } else {
                rep32((i << 16) | 0xffff)
            }
        }
        _ => {
            if cmode & 1 == 0 && op == 0 {
                let mut r = 0u64;
                for k in 0..8 {
                    r |= i << (8 * k);
                }
                r
            } else if cmode & 1 == 0 {
                let mut r = 0u64;
                for k in 0..8 {
                    if i >> k & 1 == 1 {
                        r |= 0xff << (8 * k);
                    }
                }
                r
            } else if op == 0 {
                rep32((vfp_expand_imm(imm8) as f32).to_bits() as u64)
            } else {
                vfp_expand_imm(imm8).to_bits()
            }
        }
    }
}

macro_rules! fmax_nan {
    ($x:expr, $y:expr, $max:expr) => {{
        let (x, y) = ($x, $y);
        if x.is_nan() || y.is_nan() {
            x + y
        } else if $max {
            if x == y {
                if x.is_sign_negative() { y } else { x }
            } else if x > y { x } else { y }
        } else if x == y {
            if x.is_sign_negative() { x } else { y }
        } else if x < y { x } else { y }
    }};
}

#[inline(always)]
fn fcmp_flags(a: f64, b: f64) -> u64 {
    if a.is_nan() || b.is_nan() {
        0x3 << 28
    } else if a == b {
        0x6 << 28
    } else if a < b {
        0x8 << 28
    } else {
        0x2 << 28
    }
}

/// FP -> int conversion with rounding mode (0 nearest-even, 1 +inf, 2 -inf, 3 zero, 4 ties-away).
fn f_to_int(x: f64, rmode: u32, unsigned: bool, bits64: bool) -> u64 {
    let r = match rmode {
        0 => x.round_ties_even(),
        1 => x.ceil(),
        2 => x.floor(),
        3 => x.trunc(),
        _ => x.round(),
    };
    match (unsigned, bits64) {
        (false, false) => (r as i32) as u32 as u64,
        (false, true) => (r as i64) as u64,
        (true, false) => (r as u32) as u64,
        (true, true) => r as u64,
    }
}

fn frint(x: f64, mode: u32) -> f64 {
    match mode {
        0 => x.round_ties_even(),
        1 => x.ceil(),
        2 => x.floor(),
        3 => x.trunc(),
        4 => x.round(),
        _ => x.round_ties_even(),
    }
}

impl Cpu {
    #[inline(always)]
    fn fget(&self, r: u32, ty: u32) -> f64 {
        match ty {
            0 => f32::from_bits(self.q[r as usize] as u32) as f64,
            1 => f64::from_bits(self.q[r as usize] as u64),
            _ => f16_to_f32(self.q[r as usize] as u16) as f64,
        }
    }
    #[inline(always)]
    fn fset(&mut self, r: u32, ty: u32, v: f64) {
        self.q[r as usize] = match ty {
            0 => (v as f32).to_bits() as u128,
            1 => v.to_bits() as u128,
            _ => f32_to_f16(v as f32) as u128,
        };
    }

    pub(super) fn simd(&mut self, i: u32) -> Result<(), Exit> {
        if i & 0x5F20_0000 == 0x1E00_0000 {
            // conversion between floating point and fixed point
            self.counts[class::FP] += 1;
            let sf = i >> 31 == 1;
            let ty = bits(i, 23, 22);
            let (rd, rn) = (bits(i, 4, 0), bits(i, 9, 5));
            let fbits = 64 - bits(i, 15, 10) as i32;
            if !sf && fbits > 32 {
                return Err(Exit::Undefined(i));
            }
            let scale = 2f64.powi(fbits);
            match (bits(i, 20, 19), bits(i, 18, 16)) {
                (0, 2) | (0, 3) => {
                    let raw = self.r(rn);
                    let v = match (bits(i, 18, 16) == 2, sf) {
                        (true, true) => raw as i64 as f64,
                        (true, false) => raw as i32 as f64,
                        (false, true) => raw as f64,
                        (false, false) => raw as u32 as f64,
                    };
                    self.fset(rd, ty, v / scale);
                }
                (3, 0) | (3, 1) => {
                    let x = self.fget(rn, ty);
                    let v = f_to_int(x * scale, 3, bits(i, 18, 16) == 1, sf);
                    self.w(rd, v);
                }
                _ => return Err(Exit::Undefined(i)),
            }
            return Ok(());
        }
        if i & 0x5F20_0000 == 0x1E20_0000 {
            return self.fp_scalar(i);
        }
        if i & 0x5F00_0000 == 0x1F00_0000 {
            // FMADD / FMSUB / FNMADD / FNMSUB
            self.counts[class::FP] += 1;
            let ty = bits(i, 23, 22);
            let (rd, rn, rm, ra) = (bits(i, 4, 0), bits(i, 9, 5), bits(i, 20, 16), bits(i, 14, 10));
            let o1 = bits(i, 21, 21);
            let o0 = bits(i, 15, 15);
            if ty == 0 {
                let n = f32::from_bits(self.q[rn as usize] as u32);
                let m = f32::from_bits(self.q[rm as usize] as u32);
                let a = f32::from_bits(self.q[ra as usize] as u32);
                let n = if o0 == 1 { -n } else { n };
                let a = if o1 == 1 { -a } else { a };
                let n = if o1 == 1 { -n } else { n };
                self.q[rd as usize] = n.mul_add(m, a).to_bits() as u128;
            } else {
                let n = self.fget(rn, ty);
                let m = self.fget(rm, ty);
                let a = self.fget(ra, ty);
                let n = if o0 == 1 { -n } else { n };
                let a = if o1 == 1 { -a } else { a };
                let n = if o1 == 1 { -n } else { n };
                self.fset(rd, ty, n.mul_add(m, a));
            }
            return Ok(());
        }
        if i >> 31 != 0 {
            return Err(Exit::Undefined(i));
        }
        let b2824 = bits(i, 28, 24);
        match b2824 {
            0b01110 | 0b11110 => {
                let scalar = b2824 == 0b11110;
                if bits(i, 21, 21) == 1 {
                    if bits(i, 10, 10) == 1 {
                        return self.three_same(i, scalar);
                    }
                    if bits(i, 11, 10) == 0 {
                        if scalar {
                            return Err(Exit::Undefined(i));
                        }
                        return self.three_diff(i);
                    }
                    if bits(i, 20, 17) == 0b0000 && bits(i, 11, 10) == 2 {
                        return self.two_misc(i, scalar);
                    }
                    if bits(i, 20, 17) == 0b1000 && bits(i, 11, 10) == 2 {
                        return self.across(i, scalar);
                    }
                    return Err(Exit::Undefined(i));
                }
                if bits(i, 23, 21) == 0 && bits(i, 15, 15) == 0 && bits(i, 10, 10) == 1 {
                    return self.copy(i, scalar);
                }
                if scalar {
                    return Err(Exit::Undefined(i));
                }
                if bits(i, 29, 29) == 0 && bits(i, 23, 21) == 0 && bits(i, 15, 15) == 0 && bits(i, 11, 10) == 0 {
                    return self.tbl(i);
                }
                if bits(i, 29, 29) == 0 && bits(i, 15, 15) == 0 && bits(i, 11, 10) == 2 {
                    return self.permute(i);
                }
                if bits(i, 29, 29) == 1 && bits(i, 23, 21) == 0 && bits(i, 15, 15) == 0 && bits(i, 10, 10) == 0 {
                    // EXT
                    let q = bits(i, 30, 30) == 1;
                    let idx = bits(i, 14, 11);
                    let n = self.q[bits(i, 9, 5) as usize];
                    let m = self.q[bits(i, 20, 16) as usize];
                    let r = if q {
                        if idx == 0 {
                            n
                        } else {
                            (n >> (idx * 8)) | (m << (128 - idx * 8))
                        }
                    } else {
                        let cat = ((m & 0xffff_ffff_ffff_ffff) << 64) | (n & 0xffff_ffff_ffff_ffff);
                        (cat >> (idx * 8)) & 0xffff_ffff_ffff_ffff
                    };
                    self.q[bits(i, 4, 0) as usize] = r;
                    return Ok(());
                }
                Err(Exit::Undefined(i))
            }
            0b01111 | 0b11111 => {
                let scalar = b2824 == 0b11111;
                if bits(i, 10, 10) == 1 {
                    if bits(i, 22, 19) == 0 {
                        if scalar {
                            return Err(Exit::Undefined(i));
                        }
                        return self.mod_imm(i);
                    }
                    return self.shift_imm(i, scalar);
                }
                self.indexed(i, scalar)
            }
            _ => Err(Exit::Undefined(i)),
        }
    }

    fn fp_scalar(&mut self, i: u32) -> Result<(), Exit> {
        let ty = bits(i, 23, 22);
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16);
        if bits(i, 15, 10) == 0 {
            // conversions between FP and general registers
            self.counts[class::FP] += 1;
            let sf = i >> 31 == 1;
            let rmode = bits(i, 20, 19);
            let opc = bits(i, 18, 16);
            match opc {
                0 | 1 => {
                    let x = self.fget(rn, ty);
                    let mode = match rmode {
                        0 => 0,
                        1 => 1,
                        2 => 2,
                        _ => 3,
                    };
                    let v = f_to_int(x, mode, opc == 1, sf);
                    self.w(rd, v);
                }
                4 | 5 => {
                    let x = self.fget(rn, ty);
                    let v = f_to_int(x, 4, opc == 5, sf);
                    self.w(rd, v);
                }
                2 | 3 => {
                    let raw = self.r(rn);
                    let v = if opc == 2 {
                        if sf {
                            raw as i64 as f64
                        } else {
                            raw as i32 as f64
                        }
                    } else if sf {
                        raw as f64
                    } else {
                        raw as u32 as f64
                    };
                    if ty == 0 {
                        // exact single rounding for 64-bit ints
                        let f = if opc == 2 {
                            if sf {
                                raw as i64 as f32
                            } else {
                                raw as i32 as f32
                            }
                        } else if sf {
                            raw as f32
                        } else {
                            raw as u32 as f32
                        };
                        self.q[rd as usize] = f.to_bits() as u128;
                    } else {
                        self.fset(rd, ty, v);
                    }
                }
                6 => {
                    // FMOV to general
                    let v = if rmode == 1 {
                        (self.q[rn as usize] >> 64) as u64
                    } else if ty == 0 {
                        self.q[rn as usize] as u32 as u64
                    } else if ty == 3 {
                        self.q[rn as usize] as u16 as u64
                    } else {
                        self.q[rn as usize] as u64
                    };
                    self.w(rd, v);
                }
                7 => {
                    let v = self.r(rn);
                    if rmode == 1 {
                        let lo = self.q[rd as usize] & (u64::MAX as u128);
                        self.q[rd as usize] = lo | ((v as u128) << 64);
                    } else if ty == 0 {
                        self.q[rd as usize] = v as u32 as u128;
                    } else if ty == 3 {
                        self.q[rd as usize] = v as u16 as u128;
                    } else {
                        self.q[rd as usize] = v as u128;
                    }
                }
                _ => return Err(Exit::Undefined(i)),
            }
            return Ok(());
        }
        if bits(i, 14, 10) == 0b10000 {
            let opc = bits(i, 20, 15);
            let x = self.fget(rn, ty);
            match opc {
                0 => {
                    self.counts[class::FP] += 1;
                    self.q[rd as usize] = match ty {
                        0 => self.q[rn as usize] & 0xffff_ffff,
                        1 => self.q[rn as usize] & (u64::MAX as u128),
                        _ => self.q[rn as usize] & 0xffff,
                    };
                }
                1 => {
                    self.counts[class::FP] += 1;
                    self.fset(rd, ty, x.abs())
                }
                2 => {
                    self.counts[class::FP] += 1;
                    self.fset(rd, ty, -x)
                }
                3 => {
                    self.counts[class::FDIV] += 1;
                    if ty == 0 {
                        let f = f32::from_bits(self.q[rn as usize] as u32);
                        self.q[rd as usize] = f.sqrt().to_bits() as u128;
                    } else {
                        self.fset(rd, ty, x.sqrt())
                    }
                }
                4 => {
                    self.counts[class::FP] += 1;
                    self.fset(rd, 0, x)
                }
                5 => {
                    self.counts[class::FP] += 1;
                    self.fset(rd, 1, x)
                }
                7 => {
                    self.counts[class::FP] += 1;
                    self.fset(rd, 3, x)
                }
                8..=15 => {
                    self.counts[class::FP] += 1;
                    let mode = match opc - 8 {
                        0 => 0,
                        1 => 1,
                        2 => 2,
                        3 => 3,
                        4 => 4,
                        _ => 0,
                    };
                    self.fset(rd, ty, frint(x, mode))
                }
                _ => return Err(Exit::Undefined(i)),
            }
            return Ok(());
        }
        if bits(i, 13, 10) == 0b1000 {
            self.counts[class::FP] += 1;
            let a = self.fget(rn, ty);
            let b = if bits(i, 3, 3) == 1 { 0.0 } else { self.fget(rm, ty) };
            self.set_nzcv(fcmp_flags(a, b));
            return Ok(());
        }
        if bits(i, 12, 10) == 0b100 {
            self.counts[class::FP] += 1;
            let v = vfp_expand_imm(bits(i, 20, 13));
            self.fset(rd, ty, v);
            return Ok(());
        }
        match bits(i, 11, 10) {
            1 => {
                // FCCMP / FCCMPE
                self.counts[class::FP] += 1;
                if self.cond(bits(i, 15, 12)) {
                    let a = self.fget(rn, ty);
                    let b = self.fget(rm, ty);
                    self.set_nzcv(fcmp_flags(a, b));
                } else {
                    self.set_nzcv((bits(i, 3, 0) as u64) << 28);
                }
            }
            2 => {
                let opc = bits(i, 15, 12);
                if opc == 1 {
                    self.counts[class::FDIV] += 1;
                } else {
                    self.counts[class::FP] += 1;
                }
                if ty == 0 {
                    let a = f32::from_bits(self.q[rn as usize] as u32);
                    let b = f32::from_bits(self.q[rm as usize] as u32);
                    let r = match opc {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        4 => fmax_nan!(a, b, true),
                        5 => fmax_nan!(a, b, false),
                        6 => a.max(b),
                        7 => a.min(b),
                        8 => -(a * b),
                        _ => return Err(Exit::Undefined(i)),
                    };
                    self.q[rd as usize] = r.to_bits() as u128;
                } else {
                    let a = self.fget(rn, ty);
                    let b = self.fget(rm, ty);
                    let r = match opc {
                        0 => a * b,
                        1 => a / b,
                        2 => a + b,
                        3 => a - b,
                        4 => fmax_nan!(a, b, true),
                        5 => fmax_nan!(a, b, false),
                        6 => a.max(b),
                        7 => a.min(b),
                        8 => -(a * b),
                        _ => return Err(Exit::Undefined(i)),
                    };
                    self.fset(rd, ty, r);
                }
            }
            _ => {
                // FCSEL
                self.counts[class::FP] += 1;
                let src = if self.cond(bits(i, 15, 12)) { rn } else { rm };
                let m: u128 = match ty {
                    0 => 0xffff_ffff,
                    1 => u64::MAX as u128,
                    _ => 0xffff,
                };
                self.q[rd as usize] = self.q[src as usize] & m;
            }
        }
        Ok(())
    }

    fn copy(&mut self, i: u32, scalar: bool) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let op = bits(i, 29, 29);
        let imm5 = bits(i, 20, 16);
        let imm4 = bits(i, 14, 11);
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let sz = imm5.trailing_zeros();
        if sz > 3 {
            return Err(Exit::Undefined(i));
        }
        let es = 8 << sz;
        let idx = imm5 >> (sz + 1);
        if scalar {
            // DUP (element) scalar: MOV Vd, Vn.T[idx]
            let v = lane(self.q[rn as usize], es, idx);
            self.q[rd as usize] = v as u128;
            return Ok(());
        }
        if op == 1 {
            // INS (element)
            let idx2 = imm4 >> sz;
            let v = lane(self.q[rn as usize], es, idx2);
            set_lane(&mut self.q[rd as usize], es, idx, v);
            return Ok(());
        }
        let n = if q { 128 / es } else { 64 / es };
        match imm4 {
            0 => {
                let v = lane(self.q[rn as usize], es, idx);
                let mut r = 0u128;
                for k in 0..n {
                    set_lane(&mut r, es, k, v);
                }
                self.q[rd as usize] = r;
            }
            1 => {
                let v = self.r(rn);
                let mut r = 0u128;
                for k in 0..n {
                    set_lane(&mut r, es, k, v);
                }
                self.q[rd as usize] = r;
            }
            3 => {
                let v = self.r(rn);
                set_lane(&mut self.q[rd as usize], es, idx, v);
            }
            5 => {
                let v = sext(lane(self.q[rn as usize], es, idx), es);
                self.w(rd, if q { v } else { v & 0xffff_ffff });
            }
            7 => {
                let v = lane(self.q[rn as usize], es, idx);
                self.w(rd, v);
            }
            _ => return Err(Exit::Undefined(i)),
        }
        Ok(())
    }

    fn mod_imm(&mut self, i: u32) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let op = bits(i, 29, 29);
        let cmode = bits(i, 15, 12);
        let imm8 = (bits(i, 18, 16) << 5) | bits(i, 9, 5);
        let rd = bits(i, 4, 0) as usize;
        let imm = adv_simd_expand_imm(op, cmode, imm8);
        let imm128 = (imm as u128) | ((imm as u128) << 64);
        let is_orr_bic = (cmode < 8 && cmode & 1 == 1) || (cmode >= 8 && cmode < 12 && cmode & 1 == 1);
        let r = if is_orr_bic {
            if op == 0 {
                self.q[rd] | imm128
            } else {
                self.q[rd] & !imm128
            }
        } else if op == 1 && cmode != 14 && cmode != 15 {
            !imm128
        } else {
            imm128
        };
        self.q[rd] = trunc_q(r, q);
        Ok(())
    }

    fn tbl(&mut self, i: u32) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let len = bits(i, 14, 13) + 1;
        let tbx = bits(i, 12, 12) == 1;
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16) as usize;
        let rd = bits(i, 4, 0) as usize;
        let mut table = [0u8; 64];
        for k in 0..len {
            let v = self.q[((rn + k) % 32) as usize].to_le_bytes();
            table[(k * 16) as usize..(k * 16 + 16) as usize].copy_from_slice(&v);
        }
        let idx = self.q[rm].to_le_bytes();
        let mut out = self.q[rd].to_le_bytes();
        let n = if q { 16 } else { 8 };
        for k in 0..n {
            let ix = idx[k] as u32;
            if ix < len * 16 {
                out[k] = table[ix as usize];
            } else if !tbx {
                out[k] = 0;
            }
        }
        self.q[rd] = trunc_q(u128::from_le_bytes(out), q);
        Ok(())
    }

    fn permute(&mut self, i: u32) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let es = 8 << bits(i, 23, 22);
        let n = if q { 128 / es } else { 64 / es };
        let a = self.q[bits(i, 9, 5) as usize];
        let b = self.q[bits(i, 20, 16) as usize];
        let opc = bits(i, 14, 12);
        let part = (opc >> 2) & 1;
        let mut r = 0u128;
        let half = n / 2;
        match opc & 3 {
            1 => {
                // UZP
                for k in 0..n {
                    let src = 2 * k + part;
                    let v = if src < n { lane(a, es, src) } else { lane(b, es, src - n) };
                    set_lane(&mut r, es, k, v);
                }
            }
            2 => {
                // TRN
                for p in 0..half {
                    set_lane(&mut r, es, 2 * p, lane(a, es, 2 * p + part));
                    set_lane(&mut r, es, 2 * p + 1, lane(b, es, 2 * p + part));
                }
            }
            3 => {
                // ZIP
                let base = part * half;
                for p in 0..half {
                    set_lane(&mut r, es, 2 * p, lane(a, es, base + p));
                    set_lane(&mut r, es, 2 * p + 1, lane(b, es, base + p));
                }
            }
            _ => return Err(Exit::Undefined(i)),
        }
        self.q[bits(i, 4, 0) as usize] = r;
        Ok(())
    }

    fn three_same(&mut self, i: u32, scalar: bool) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let u = bits(i, 29, 29);
        let size = bits(i, 23, 22);
        let opc = bits(i, 15, 11);
        let rd = bits(i, 4, 0) as usize;
        let a = self.q[bits(i, 9, 5) as usize];
        let b = self.q[bits(i, 20, 16) as usize];
        let d = self.q[rd];
        // floating point group: opcode 11xxx
        if opc >= 0b11000 {
            let sz = size & 1;
            let es = if sz == 1 { 64 } else { 32 };
            let n = if scalar { 1 } else if q { 128 / es } else { 64 / es };
            let o1 = size >> 1;
            let pairwise = u == 1 && !scalar && ((opc == 0b11010 && o1 == 0) || opc == 0b11110 || opc == 0b11000);
            let mut r = 0u128;
            let get = |v: u128, k: u32| -> f64 {
                if es == 32 {
                    f32::from_bits(lane(v, 32, k) as u32) as f64
                } else {
                    f64::from_bits(lane(v, 64, k))
                }
            };
            let enc = |x: f64| -> u64 {
                if es == 32 {
                    (x as f32).to_bits() as u64
                } else {
                    x.to_bits()
                }
            };
            if opc == 0b11111 && u == 1 {
                self.counts[class::FDIV] += n as u64;
            }
            for k in 0..n {
                let (x, y) = if pairwise {
                    let src = 2 * k;
                    let pick = |s: u32| if s < n { get(a, s) } else { get(b, s - n) };
                    (pick(src), pick(src + 1))
                } else {
                    (get(a, k), get(b, k))
                };
                let dv = get(d, k);
                let mask_res = |c: bool| if c { mask(es) } else { 0 };
                let res: u64 = match (opc, u, o1) {
                    (0b11010, 0, 0) => enc(x + y),
                    (0b11010, 0, 1) => enc(x - y),
                    (0b11010, 1, 0) => enc(x + y),
                    (0b11010, 1, 1) => enc((x - y).abs()),
                    (0b11011, 1, 0) | (0b11011, 0, 0) => enc(x * y),
                    (0b11111, 1, 0) => enc(x / y),
                    (0b11111, 0, 0) => enc(2.0 - x * y),
                    (0b11111, 0, 1) => enc((3.0 - x * y) / 2.0),
                    (0b11110, _, 0) => enc(fmax_nan!(x, y, true)),
                    (0b11110, _, 1) => enc(fmax_nan!(x, y, false)),
                    (0b11000, _, 0) => enc(x.max(y)),
                    (0b11000, _, 1) => enc(x.min(y)),
                    (0b11001, 0, 0) => enc(x.mul_add(y, dv)),
                    (0b11001, 0, 1) => enc((-x).mul_add(y, dv)),
                    (0b11100, 0, 0) => mask_res(x == y),
                    (0b11100, 1, 0) => mask_res(x >= y),
                    (0b11100, 1, 1) => mask_res(x > y),
                    (0b11101, 1, 0) => mask_res(x.abs() >= y.abs()),
                    (0b11101, 1, 1) => mask_res(x.abs() > y.abs()),
                    _ => return Err(Exit::Undefined(i)),
                };
                set_lane(&mut r, es, k, res);
            }
            self.q[rd] = if scalar { r & (mask(es) as u128) } else { trunc_q(r, q) };
            return Ok(());
        }
        // bitwise logical group
        if opc == 0b00011 {
            let r = match (u, size) {
                (0, 0) => a & b,
                (0, 1) => a & !b,
                (0, 2) => a | b,
                (0, 3) => a | !b,
                (1, 0) => a ^ b,
                (1, 1) => (a & d) | (b & !d), // BSL
                (1, 2) => (d & !b) | (a & b), // BIT
                _ => (d & b) | (a & !b),      // BIF
            };
            self.q[rd] = trunc_q(r, q);
            return Ok(());
        }
        let es = 8u32 << size;
        let n = if scalar { 1 } else if q { 128 / es } else { 64 / es };
        let mut r = 0u128;
        let sx = |v: u64| sext(v, es) as i64;
        if opc == 0b10011 && u == 0 {
            self.counts[class::MUL] += 1;
        }
        for k in 0..n {
            let (x, y) = if opc == 0b10111 || opc == 0b10100 || opc == 0b10101 {
                let src = 2 * k;
                let pick = |s: u32| if s < n { lane(a, es, s) } else { lane(b, es, s - n) };
                (pick(src), pick(src + 1))
            } else {
                (lane(a, es, k), lane(b, es, k))
            };
            let dv = lane(d, es, k);
            let m = mask(es);
            let t = |c: bool| if c { m } else { 0 };
            let res = match (opc, u) {
                (0b10000, 0) => x.wrapping_add(y),
                (0b10000, 1) => x.wrapping_sub(y),
                (0b10111, 0) => x.wrapping_add(y),
                (0b00110, 0) => t(sx(x) > sx(y)),
                (0b00110, 1) => t(x > y),
                (0b00111, 0) => t(sx(x) >= sx(y)),
                (0b00111, 1) => t(x >= y),
                (0b10001, 0) => t(x & y != 0),
                (0b10001, 1) => t(x == y),
                (0b10011, 0) => x.wrapping_mul(y),
                (0b10010, 0) => dv.wrapping_add(x.wrapping_mul(y)),
                (0b10010, 1) => dv.wrapping_sub(x.wrapping_mul(y)),
                (0b01100, 0) | (0b10100, 0) => {
                    if sx(x) > sx(y) {
                        x
                    } else {
                        y
                    }
                }
                (0b01100, 1) | (0b10100, 1) => x.max(y),
                (0b01101, 0) | (0b10101, 0) => {
                    if sx(x) < sx(y) {
                        x
                    } else {
                        y
                    }
                }
                (0b01101, 1) | (0b10101, 1) => x.min(y),
                (0b01110, 0) => (sx(x) - sx(y)).unsigned_abs(),
                (0b01110, 1) => x.abs_diff(y),
                (0b01111, 0) => dv.wrapping_add((sx(x) - sx(y)).unsigned_abs()),
                (0b01111, 1) => dv.wrapping_add(x.abs_diff(y)),
                (0b00000, 0) => ((sx(x) + sx(y)) >> 1) as u64,
                (0b00000, 1) => (x + y) >> 1,
                (0b00010, 0) => ((sx(x) + sx(y) + 1) >> 1) as u64,
                (0b00010, 1) => (x + y + 1) >> 1,
                (0b00001, 1) => (x + y).min(m),
                (0b00001, 0) => {
                    let s = (sx(x) as i128) + (sx(y) as i128);
                    let lim = (1i128 << (es - 1)) - 1;
                    s.clamp(-lim - 1, lim) as u64
                }
                (0b00101, 1) => x.saturating_sub(y),
                (0b00101, 0) => {
                    let s = (sx(x) as i128) - (sx(y) as i128);
                    let lim = (1i128 << (es - 1)) - 1;
                    s.clamp(-lim - 1, lim) as u64
                }
                (0b01000, _) => {
                    let sh = (y & 0xff) as u8 as i8 as i32;
                    if u == 1 {
                        if sh >= 0 {
                            if sh as u32 >= es {
                                0
                            } else {
                                x << sh
                            }
                        } else if (-sh) as u32 >= es {
                            0
                        } else {
                            x >> (-sh)
                        }
                    } else if sh >= 0 {
                        if sh as u32 >= es {
                            0
                        } else {
                            x << sh
                        }
                    } else {
                        let s = (-sh).min(es as i32 - 1);
                        (sx(x) >> s) as u64
                    }
                }
                _ => return Err(Exit::Undefined(i)),
            };
            set_lane(&mut r, es, k, res);
        }
        self.q[rd] = if scalar { r & (mask(es) as u128) } else { trunc_q(r, q) };
        Ok(())
    }

    fn three_diff(&mut self, i: u32) -> Result<(), Exit> {
        let q = bits(i, 30, 30);
        let u = bits(i, 29, 29) == 1;
        let size = bits(i, 23, 22);
        let opc = bits(i, 15, 12);
        let es = 8u32 << size; // narrow element size
        let wes = es * 2;
        let rd = bits(i, 4, 0) as usize;
        let a = self.q[bits(i, 9, 5) as usize];
        let b = self.q[bits(i, 20, 16) as usize];
        let d = self.q[rd];
        let n = 64 / es;
        let off = q * n; // the "2" variants use the upper half
        let ext = |v: u64, w: u32| if u { v } else { sext(v, w) };
        let mut r = 0u128;
        if opc == 0b0100 || opc == 0b0110 {
            // ADDHN / SUBHN
            for k in 0..n {
                let x = lane(a, wes, k);
                let y = lane(b, wes, k);
                let s = if opc == 0b0100 { x.wrapping_add(y) } else { x.wrapping_sub(y) };
                set_lane(&mut r, es, k, s >> es);
            }
            let res = if q == 1 { (d & (u64::MAX as u128)) | (r << 64) } else { r };
            self.q[rd] = res;
            return Ok(());
        }
        for k in 0..n {
            let x = match opc {
                0b0001 | 0b0011 => lane(a, wes, k),
                _ => ext(lane(a, es, k + off), es),
            };
            let y = ext(lane(b, es, k + off), es);
            let acc = lane(d, wes, k);
            let res = match opc {
                0b0000 | 0b0001 => x.wrapping_add(y),
                0b0010 | 0b0011 => x.wrapping_sub(y),
                0b1100 => x.wrapping_mul(y),
                0b1000 => acc.wrapping_add(x.wrapping_mul(y)),
                0b1010 => acc.wrapping_sub(x.wrapping_mul(y)),
                0b0111 => {
                    if u {
                        x.abs_diff(y)
                    } else {
                        (x as i64 - y as i64).unsigned_abs()
                    }
                }
                0b0101 => acc.wrapping_add(if u { x.abs_diff(y) } else { (x as i64 - y as i64).unsigned_abs() }),
                0b1110 => {
                    // PMULL (8-bit polynomial)
                    let mut p = 0u64;
                    for bit in 0..es {
                        if (y >> bit) & 1 == 1 {
                            p ^= x << bit;
                        }
                    }
                    p
                }
                _ => return Err(Exit::Undefined(i)),
            };
            set_lane(&mut r, wes, k, res);
        }
        self.counts[class::MUL] += 1;
        self.q[rd] = r;
        Ok(())
    }

    fn two_misc(&mut self, i: u32, scalar: bool) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let u = bits(i, 29, 29);
        let size = bits(i, 23, 22);
        let opc = bits(i, 16, 12);
        let rd = bits(i, 4, 0) as usize;
        let a = self.q[bits(i, 9, 5) as usize];
        // floating point forms
        let fp = matches!(opc, 0b01100..=0b01111 | 0b11000..=0b11111) && !(opc == 0b01110 && size < 2 && false);
        if fp && (opc >= 0b11000 || (opc >= 0b01100 && size >= 2)) {
            let sz = size & 1;
            let es = if sz == 1 { 64 } else { 32 };
            let n = if scalar { 1 } else if q { 128 / es } else { 64 / es };
            let o2 = size >> 1;
            let mut r = 0u128;
            for k in 0..n {
                let raw = lane(a, es, k);
                let x = if es == 32 { f32::from_bits(raw as u32) as f64 } else { f64::from_bits(raw) };
                let enc = |v: f64| if es == 32 { (v as f32).to_bits() as u64 } else { v.to_bits() };
                let t = |c: bool| if c { mask(es) } else { 0 };
                let res = match (opc, u, o2) {
                    (0b01111, 0, 1) => enc(x.abs()),
                    (0b01111, 1, 1) => enc(-x),
                    (0b11111, 1, 1) => {
                        self.counts[class::FDIV] += 1;
                        if es == 32 {
                            f32::from_bits(raw as u32).sqrt().to_bits() as u64
                        } else {
                            x.sqrt().to_bits()
                        }
                    }
                    (0b11101, 0, 0) => {
                        if es == 32 {
                            (raw as u32 as i32 as f32).to_bits() as u64
                        } else {
                            (raw as i64 as f64).to_bits()
                        }
                    }
                    (0b11101, 1, 0) => {
                        if es == 32 {
                            (raw as u32 as f32).to_bits() as u64
                        } else {
                            (raw as f64).to_bits()
                        }
                    }
                    (0b11101, 0, 1) | (0b11101, 1, 1) => {
                        // FRECPE / FRSQRTE: approximations; we compute exact values
                        if u == 0 {
                            enc(1.0 / x)
                        } else {
                            enc(1.0 / x.sqrt())
                        }
                    }
                    (0b11011, _, 1) => f_to_int(x, 3, u == 1, es == 64) & mask(es),
                    (0b11010, _, 1) => f_to_int(x, 1, u == 1, es == 64) & mask(es),
                    (0b11011, _, 0) => f_to_int(x, 2, u == 1, es == 64) & mask(es),
                    (0b11010, _, 0) => f_to_int(x, 0, u == 1, es == 64) & mask(es),
                    (0b11100, _, 0) => f_to_int(x, 4, u == 1, es == 64) & mask(es),
                    (0b11000, _, 0) => enc(frint(x, if u == 1 { 4 } else { 0 })),
                    (0b11000, _, 1) => enc(frint(x, 1)),
                    (0b11001, _, 0) => enc(frint(x, if u == 1 { 0 } else { 2 })),
                    (0b11001, _, 1) => enc(frint(x, if u == 1 { 0 } else { 3 })),
                    (0b01100, 0, 1) => t(x > 0.0),
                    (0b01100, 1, 1) => t(x >= 0.0),
                    (0b01101, 0, 1) => t(x == 0.0),
                    (0b01101, 1, 1) => t(x <= 0.0),
                    (0b01110, 0, 1) => t(x < 0.0),
                    _ => return Err(Exit::Undefined(i)),
                };
                set_lane(&mut r, es, k, res);
            }
            self.q[rd] = if scalar { r & (mask(es) as u128) } else { trunc_q(r, q) };
            return Ok(());
        }
        // narrowing / widening FP conversions
        if opc == 0b10110 && u == 0 {
            // FCVTN: double->single (sz=1) or single->half (sz=0)
            let mut r = 0u128;
            if size & 1 == 1 {
                for k in 0..2 {
                    let x = f64::from_bits(lane(a, 64, k));
                    set_lane(&mut r, 32, k, (x as f32).to_bits() as u64);
                }
            } else {
                for k in 0..4 {
                    let x = f32::from_bits(lane(a, 32, k) as u32);
                    set_lane(&mut r, 16, k, f32_to_f16(x) as u64);
                }
            }
            let d = self.q[rd];
            self.q[rd] = if q { (d & (u64::MAX as u128)) | (r << 64) } else { r };
            return Ok(());
        }
        if opc == 0b10111 && u == 0 {
            // FCVTL
            let src = if q { a >> 64 } else { a };
            let mut r = 0u128;
            if size & 1 == 1 {
                for k in 0..2 {
                    let x = f32::from_bits(lane(src, 32, k) as u32) as f64;
                    set_lane(&mut r, 64, k, x.to_bits());
                }
            } else {
                for k in 0..4 {
                    let x = f16_to_f32(lane(src, 16, k) as u16);
                    set_lane(&mut r, 32, k, x.to_bits() as u64);
                }
            }
            self.q[rd] = r;
            return Ok(());
        }
        let es = 8u32 << size;
        let n = if scalar { 1 } else if q { 128 / es } else { 64 / es };
        let mut r = 0u128;
        match (opc, u) {
            (0b00000, _) | (0b00001, 0) => {
                // REV64 / REV32 / REV16: reverse elements within containers
                let container = match (opc, u) {
                    (0, 0) => 64,
                    (0, 1) => 32,
                    _ => 16,
                };
                let per = container / es;
                for k in 0..n {
                    let base = (k / per) * per;
                    let src = base + (per - 1 - (k - base));
                    set_lane(&mut r, es, k, lane(a, es, src));
                }
            }
            (0b00101, 0) => {
                for k in 0..n {
                    set_lane(&mut r, 8, k, (lane(a, 8, k) as u8).count_ones() as u64);
                }
            }
            (0b00101, 1) => {
                if size == 0 {
                    r = !a;
                } else {
                    for k in 0..n {
                        set_lane(&mut r, 8, k, (lane(a, 8, k) as u8).reverse_bits() as u64);
                    }
                }
            }
            (0b10010, 0) | (0b10100, _) | (0b10010, 1) => {
                // XTN / SQXTN / UQXTN / SQXTUN (narrow to es from 2*es)
                let wes = es * 2;
                let cnt = 64 / es;
                for k in 0..cnt {
                    let x = lane(a, wes, k);
                    let v = match (opc, u) {
                        (0b10010, 0) => x,
                        (0b10100, 1) => x.min(mask(es)),
                        (0b10100, 0) => {
                            let s = sext(x, wes) as i64;
                            let lim = (1i64 << (es - 1)) - 1;
                            s.clamp(-lim - 1, lim) as u64
                        }
                        _ => {
                            let s = sext(x, wes) as i64;
                            s.clamp(0, mask(es) as i64) as u64
                        }
                    };
                    set_lane(&mut r, es, k, v);
                }
                let d = self.q[rd];
                self.q[rd] = if scalar {
                    r & mask(es) as u128
                } else if q {
                    (d & (u64::MAX as u128)) | (r << 64)
                } else {
                    r
                };
                return Ok(());
            }
            _ => {
                for k in 0..n {
                    let x = lane(a, es, k);
                    let sx = sext(x, es) as i64;
                    let m = mask(es);
                    let t = |c: bool| if c { m } else { 0 };
                    let v = match (opc, u) {
                        (0b01000, 0) => t(sx > 0),
                        (0b01000, 1) => t(sx >= 0),
                        (0b01001, 0) => t(x == 0),
                        (0b01001, 1) => t(sx <= 0),
                        (0b01010, 0) => t(sx < 0),
                        (0b01011, 0) => sx.unsigned_abs(),
                        (0b01011, 1) => x.wrapping_neg(),
                        (0b00100, 0) => {
                            ((x ^ ((sx >> 1) as u64)) & m).leading_zeros() as u64 - (64 - es as u64) - 1
                        }
                        (0b00100, 1) => (x.leading_zeros() as u64) - (64 - es as u64),
                        (0b00010, _) => {
                            // SADDLP / UADDLP handled loosely as widening pairwise add
                            return self.addlp(i, u == 1, size, q, rd, a, false);
                        }
                        (0b00110, _) => return self.addlp(i, u == 1, size, q, rd, a, true),
                        _ => return Err(Exit::Undefined(i)),
                    };
                    set_lane(&mut r, es, k, v);
                }
            }
        }
        self.q[rd] = if scalar { r & (mask(es) as u128) } else { trunc_q(r, q) };
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn addlp(&mut self, _i: u32, u: bool, size: u32, q: bool, rd: usize, a: u128, acc: bool) -> Result<(), Exit> {
        let es = 8u32 << size;
        let wes = es * 2;
        let n = if q { 128 / wes } else { 64 / wes };
        let mut r = if acc { self.q[rd] } else { 0 };
        for k in 0..n {
            let x = lane(a, es, 2 * k);
            let y = lane(a, es, 2 * k + 1);
            let s = if u { x + y } else { (sext(x, es) as i64 + sext(y, es) as i64) as u64 };
            let base = if acc { lane(r, wes, k) } else { 0 };
            set_lane(&mut r, wes, k, base.wrapping_add(s));
        }
        self.q[rd] = trunc_q(r, q);
        Ok(())
    }

    fn across(&mut self, i: u32, scalar: bool) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let u = bits(i, 29, 29);
        let size = bits(i, 23, 22);
        let opc = bits(i, 16, 12);
        let rd = bits(i, 4, 0) as usize;
        let a = self.q[bits(i, 9, 5) as usize];
        if scalar {
            // scalar pairwise: ADDP Dd, Vn.2D ; FADDP / FMAXP / FMINP (2 lanes)
            let es = if opc == 0b11011 { 64 } else if size & 1 == 1 { 64 } else { 32 };
            let x = lane(a, es, 0);
            let y = lane(a, es, 1);
            let v = match (opc, u) {
                (0b11011, 0) => x.wrapping_add(y),
                (0b01101, 1) => {
                    if es == 32 {
                        (f32::from_bits(x as u32) + f32::from_bits(y as u32)).to_bits() as u64
                    } else {
                        (f64::from_bits(x) + f64::from_bits(y)).to_bits()
                    }
                }
                (0b01111, 1) | (0b01100, 1) => {
                    let (fx, fy) = if es == 32 {
                        (f32::from_bits(x as u32) as f64, f32::from_bits(y as u32) as f64)
                    } else {
                        (f64::from_bits(x), f64::from_bits(y))
                    };
                    let mx = size >> 1 == 0;
                    let r = if opc == 0b01111 {
                        fmax_nan!(fx, fy, mx)
                    } else if mx {
                        fx.max(fy)
                    } else {
                        fx.min(fy)
                    };
                    if es == 32 {
                        (r as f32).to_bits() as u64
                    } else {
                        r.to_bits()
                    }
                }
                _ => return Err(Exit::Undefined(i)),
            };
            self.q[rd] = v as u128;
            return Ok(());
        }
        if opc == 0b01111 || opc == 0b01100 {
            // FMAXV / FMINV / FMAXNMV / FMINNMV (single, 4 lanes)
            let mx = size >> 1 == 0;
            let mut acc = f32::from_bits(lane(a, 32, 0) as u32);
            let n = if q { 4 } else { 2 };
            for k in 1..n {
                let x = f32::from_bits(lane(a, 32, k) as u32);
                acc = if opc == 0b01111 {
                    fmax_nan!(acc, x, mx)
                } else if mx {
                    acc.max(x)
                } else {
                    acc.min(x)
                };
            }
            self.q[rd] = acc.to_bits() as u128;
            return Ok(());
        }
        let es = 8u32 << size;
        let n = if q { 128 / es } else { 64 / es };
        let mut acc: u64 = lane(a, es, 0);
        let mut wide: i128 = if u == 1 { acc as i128 } else { sext(acc, es) as i64 as i128 };
        for k in 1..n {
            let x = lane(a, es, k);
            match (opc, u) {
                (0b11011, _) => acc = acc.wrapping_add(x),
                (0b01010, 1) => acc = acc.max(x),
                (0b11010, 1) => acc = acc.min(x),
                (0b01010, 0) => {
                    if (sext(x, es) as i64) > (sext(acc, es) as i64) {
                        acc = x
                    }
                }
                (0b11010, 0) => {
                    if (sext(x, es) as i64) < (sext(acc, es) as i64) {
                        acc = x
                    }
                }
                (0b00011, _) => {
                    wide += if u == 1 { x as i128 } else { sext(x, es) as i64 as i128 };
                }
                _ => return Err(Exit::Undefined(i)),
            }
        }
        self.q[rd] = if opc == 0b00011 {
            (wide as u128) & (mask(es * 2) as u128)
        } else {
            (acc & mask(es)) as u128
        };
        Ok(())
    }

    fn shift_imm(&mut self, i: u32, scalar: bool) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let u = bits(i, 29, 29);
        let immh = bits(i, 22, 19);
        let immb = bits(i, 18, 16);
        let opc = bits(i, 15, 11);
        let rd = bits(i, 4, 0) as usize;
        let a = self.q[bits(i, 9, 5) as usize];
        let d = self.q[rd];
        let hsb = 31 - immh.leading_zeros();
        let es = 8u32 << hsb;
        let immhb = (immh << 3) | immb;
        let right = 2 * es - immhb; // shift for right shifts
        let left = immhb - es; // shift for left shifts
        let n = if scalar { 1 } else if q { 128 / es } else { 64 / es };
        let mut r = 0u128;
        match opc {
            0b10100 => {
                // SSHLL / USHLL (es is the narrow size)
                let src = if q { a >> 64 } else { a };
                let cnt = 64 / es;
                for k in 0..cnt {
                    let x = lane(src, es, k);
                    let x = if u == 1 { x } else { sext(x, es) };
                    set_lane(&mut r, es * 2, k, x << left);
                }
                self.q[rd] = r;
                return Ok(());
            }
            0b10000 | 0b10001 | 0b10010 | 0b10011 => {
                // SHRN / RSHRN / SQSHRN / UQSHRN / SQSHRUN (narrow: es is narrow size)
                let wes = es * 2;
                let cnt = 64 / es;
                for k in 0..cnt {
                    let x = lane(a, wes, k);
                    let v = match (opc, u) {
                        (0b10000, 0) => x >> right,
                        (0b10001, 0) => (x + (1u64 << (right - 1))) >> right,
                        (0b10010, 1) => (x >> right).min(mask(es)),
                        (0b10000, 1) | (0b10001, 1) => {
                            let s = (sext(x, wes) as i64) >> right;
                            s.clamp(0, mask(es) as i64) as u64
                        }
                        _ => {
                            let s = (sext(x, wes) as i64) >> right;
                            let lim = (1i64 << (es - 1)) - 1;
                            s.clamp(-lim - 1, lim) as u64
                        }
                    };
                    set_lane(&mut r, es, k, v);
                }
                self.q[rd] = if scalar {
                    r & mask(es) as u128
                } else if q {
                    (d & (u64::MAX as u128)) | (r << 64)
                } else {
                    r
                };
                return Ok(());
            }
            _ => {}
        }
        for k in 0..n {
            let x = lane(a, es, k);
            let acc = lane(d, es, k);
            let sx = sext(x, es) as i64;
            let v = match (opc, u) {
                (0b00000, 0) => (sx >> right.min(es - 1)) as u64,
                (0b00000, 1) => {
                    if right >= es {
                        0
                    } else {
                        x >> right
                    }
                }
                (0b00010, 0) => acc.wrapping_add((sx >> right.min(es - 1)) as u64),
                (0b00010, 1) => acc.wrapping_add(if right >= es { 0 } else { x >> right }),
                (0b00100, 0) => ((sx as i128 + (1i128 << (right - 1))) >> right) as u64,
                (0b00100, 1) => ((x as u128 + (1u128 << (right - 1))) >> right) as u64,
                (0b01010, 0) => x << left,
                (0b01010, 1) => (acc & mask(left)) | (x << left),
                (0b01000, 1) => {
                    if right >= es {
                        acc
                    } else {
                        (acc & !(mask(es) >> right)) | (x >> right)
                    }
                }
                (0b01110, 1) => (sx << left).clamp(0, mask(es) as i64) as u64,
                (0b01110, 0) => {
                    let s = (sx as i128) << left;
                    let lim = (1i128 << (es - 1)) - 1;
                    s.clamp(-lim - 1, lim) as u64
                }
                (0b11100, _) => {
                    // SCVTF/UCVTF fixed point
                    let f = if u == 1 { x as f64 } else { sx as f64 } / 2f64.powi(right as i32);
                    if es == 32 {
                        (f as f32).to_bits() as u64
                    } else {
                        f.to_bits()
                    }
                }
                (0b11111, _) => {
                    let f = if es == 32 { f32::from_bits(x as u32) as f64 } else { f64::from_bits(x) };
                    f_to_int(f * 2f64.powi(right as i32), 3, u == 1, es == 64) & mask(es)
                }
                _ => return Err(Exit::Undefined(i)),
            };
            set_lane(&mut r, es, k, v);
        }
        self.q[rd] = if scalar { r & (mask(es) as u128) } else { trunc_q(r, q) };
        Ok(())
    }

    fn indexed(&mut self, i: u32, scalar: bool) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let u = bits(i, 29, 29);
        let size = bits(i, 23, 22);
        let opc = bits(i, 15, 12);
        let l = bits(i, 21, 21);
        let mbit = bits(i, 20, 20);
        let h = bits(i, 11, 11);
        let rd = bits(i, 4, 0) as usize;
        let a = self.q[bits(i, 9, 5) as usize];
        let d = self.q[rd];
        let fp = matches!(opc, 0b0001 | 0b0101 | 0b1001) && u == 0 || (opc == 0b1001 && u == 1);
        if fp {
            let sz = size & 1;
            let (es, idx, rm) = if sz == 1 { (64, h, bits(i, 20, 16)) } else { (32, (h << 1) | l, bits(i, 20, 16)) };
            let b = self.q[rm as usize];
            let n = if scalar { 1 } else if q { 128 / es } else { 64 / es };
            let get = |v: u128, k: u32| if es == 32 { f32::from_bits(lane(v, 32, k) as u32) as f64 } else { f64::from_bits(lane(v, 64, k)) };
            let y = get(b, idx);
            let mut r = 0u128;
            for k in 0..n {
                let x = get(a, k);
                let acc = get(d, k);
                let v = match opc {
                    0b1001 => x * y,
                    0b0001 => x.mul_add(y, acc),
                    _ => (-x).mul_add(y, acc),
                };
                let enc = if es == 32 { (v as f32).to_bits() as u64 } else { v.to_bits() };
                set_lane(&mut r, es, k, enc);
            }
            self.q[rd] = if scalar { r & (mask(es) as u128) } else { trunc_q(r, q) };
            return Ok(());
        }
        let es = 8u32 << size;
        let (idx, rm) = if size == 1 { ((h << 2) | (l << 1) | mbit, bits(i, 19, 16)) } else { ((h << 1) | l, bits(i, 20, 16)) };
        let b = self.q[rm as usize];
        let y = lane(b, es, idx);
        self.counts[class::MUL] += 1;
        match opc {
            0b1000 | 0b0000 | 0b0100 => {
                let n = if q { 128 / es } else { 64 / es };
                let mut r = 0u128;
                for k in 0..n {
                    let x = lane(a, es, k);
                    let acc = lane(d, es, k);
                    let p = x.wrapping_mul(y);
                    let v = match (opc, u) {
                        (0b1000, 0) => p,
                        (0b0000, 1) => acc.wrapping_add(p),
                        (0b0100, 1) => acc.wrapping_sub(p),
                        _ => return Err(Exit::Undefined(i)),
                    };
                    set_lane(&mut r, es, k, v);
                }
                self.q[rd] = trunc_q(r, q);
            }
            0b1010 | 0b0010 | 0b0110 => {
                let wes = es * 2;
                let n = 64 / es;
                let off = if q { n } else { 0 };
                let ys = if u == 1 { y } else { sext(y, es) };
                let mut r = 0u128;
                for k in 0..n {
                    let x = lane(a, es, k + off);
                    let x = if u == 1 { x } else { sext(x, es) };
                    let p = x.wrapping_mul(ys);
                    let acc = lane(d, wes, k);
                    let v = match opc {
                        0b1010 => p,
                        0b0010 => acc.wrapping_add(p),
                        _ => acc.wrapping_sub(p),
                    };
                    set_lane(&mut r, wes, k, v);
                }
                self.q[rd] = r;
            }
            _ => return Err(Exit::Undefined(i)),
        }
        Ok(())
    }

    // ----------------------------------------------------------- SIMD loads/stores

    pub(super) fn simd_ldst_multi(&mut self, mem: &mut Mem, i: u32) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let load = bits(i, 22, 22) == 1;
        let post = bits(i, 23, 23) == 1;
        let opc = bits(i, 15, 12);
        let size = bits(i, 11, 10);
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16);
        let (regs, selem) = match opc {
            0b0000 => (4, 4),
            0b0010 => (4, 1),
            0b0100 => (3, 3),
            0b0110 => (3, 1),
            0b0111 => (1, 1),
            0b1000 => (2, 2),
            0b1010 => (2, 1),
            _ => return Err(Exit::Undefined(i)),
        };
        let es = 8u32 << size;
        let ebytes = (es / 8) as u64;
        let elems = if q { 128 / es } else { 64 / es };
        let base = self.rsp(rn);
        let mut a = base;
        let total;
        if selem == 1 {
            // LD1/ST1 multiple registers: contiguous whole registers
            let bytes = if q { 16 } else { 8 };
            for r in 0..regs {
                let t = ((rt + r) % 32) as usize;
                if load {
                    self.counts[class::LOAD] += 1;
                    self.q[t] = if q { mem.r128(a)? } else { mem.r64(a)? as u128 };
                } else {
                    self.counts[class::STORE] += 1;
                    if q {
                        mem.w128(a, self.q[t])?
                    } else {
                        mem.w64(a, self.q[t] as u64)?
                    }
                }
                a += bytes;
            }
            total = bytes * regs as u64;
        } else {
            // interleaved structures
            if load {
                for r in 0..selem {
                    self.q[((rt + r) % 32) as usize] = 0;
                }
            }
            for e in 0..elems {
                for s in 0..selem {
                    let t = ((rt + s) % 32) as usize;
                    if load {
                        let v = Self::load_sized(mem, a, size)?;
                        set_lane(&mut self.q[t], es, e, v);
                    } else {
                        Self::store_sized(mem, a, size, lane(self.q[t], es, e))?;
                    }
                    a += ebytes;
                }
            }
            if load {
                self.counts[class::LOAD] += selem as u64;
            } else {
                self.counts[class::STORE] += selem as u64;
            }
            total = ebytes * (elems * selem) as u64;
        }
        if post {
            let inc = if rm == 31 { total } else { self.r(rm) };
            self.wsp(rn, base.wrapping_add(inc));
        }
        Ok(())
    }

    pub(super) fn simd_ldst_single(&mut self, mem: &mut Mem, i: u32) -> Result<(), Exit> {
        let q = bits(i, 30, 30) == 1;
        let load = bits(i, 22, 22) == 1;
        let post = bits(i, 23, 23) == 1;
        let r = bits(i, 21, 21);
        let opc = bits(i, 15, 13);
        let s = bits(i, 12, 12);
        let size = bits(i, 11, 10);
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16);
        let selem = (((opc & 1) << 1) | r) + 1;
        let base = self.rsp(rn);
        let (scale, idx) = match opc >> 1 {
            0 => (0, ((q as u32) << 3) | (s << 2) | size),
            1 => (1, ((q as u32) << 2) | (s << 1) | (size >> 1)),
            2 => {
                if size & 1 == 0 {
                    (2, ((q as u32) << 1) | s)
                } else {
                    (3, q as u32)
                }
            }
            _ => (size, 0), // replicate
        };
        let es = 8u32 << scale;
        let eb = 1u64 << scale;
        let mut a = base;
        if opc >> 1 == 3 {
            // LD1R..LD4R
            let n = if q { 128 / es } else { 64 / es };
            for k in 0..selem {
                let v = Self::load_sized(mem, a, scale)?;
                let mut reg = 0u128;
                for e in 0..n {
                    set_lane(&mut reg, es, e, v);
                }
                self.q[((rt + k) % 32) as usize] = reg;
                a += eb;
            }
            self.counts[class::LOAD] += 1;
        } else {
            for k in 0..selem {
                let t = ((rt + k) % 32) as usize;
                if load {
                    let v = Self::load_sized(mem, a, scale)?;
                    set_lane(&mut self.q[t], es, idx, v);
                } else {
                    Self::store_sized(mem, a, scale, lane(self.q[t], es, idx))?;
                }
                a += eb;
            }
            if load {
                self.counts[class::LOAD] += 1;
            } else {
                self.counts[class::STORE] += 1;
            }
        }
        if post {
            let inc = if rm == 31 { eb * selem as u64 } else { self.r(rm) };
            self.wsp(rn, base.wrapping_add(inc));
        }
        Ok(())
    }
}
