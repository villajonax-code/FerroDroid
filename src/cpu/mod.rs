//! AArch64 (ARMv8.0-A + common v8.1 atomics) user-mode interpreter.
//!
//! The interpreter decodes and executes one instruction at a time. Every
//! instruction is tagged with a cost class; the device profile turns the
//! per-class counters into estimated cycles on the emulated phone's cores.

mod simd;

use crate::mem::{Fault, Mem};

/// Cost classes used by the device performance model.
pub mod class {
    pub const ALU: usize = 0;
    pub const MUL: usize = 1;
    pub const DIV: usize = 2;
    pub const LOAD: usize = 3;
    pub const STORE: usize = 4;
    pub const BRANCH: usize = 5;
    pub const FP: usize = 6;
    pub const FDIV: usize = 7;
    pub const SIMD: usize = 8;
    pub const ATOMIC: usize = 9;
    pub const SYS: usize = 10;
    pub const COUNT: usize = 11;
    pub const NAMES: [&str; COUNT] = [
        "alu", "mul", "div", "load", "store", "branch", "fp", "fdiv_sqrt", "simd", "atomic", "system",
    ];
}

#[derive(Debug, Clone, Copy)]
pub enum Exit {
    /// `svc #imm` executed (imm 0 = Linux syscall, others = HLE calls).
    Svc(u16),
    Brk(u16),
    Fault(Fault),
    Undefined(u32),
    /// Instruction budget for this slice used up.
    Budget,
}

impl From<Fault> for Exit {
    fn from(f: Fault) -> Exit {
        Exit::Fault(f)
    }
}

#[derive(Clone)]
pub struct Cpu {
    /// x0..x30, and x[31] = SP.
    pub x: [u64; 32],
    pub pc: u64,
    pub n: bool,
    pub z: bool,
    pub c: bool,
    pub v: bool,
    pub q: [u128; 32],
    pub fpcr: u64,
    pub fpsr: u64,
    pub tpidr: u64,
    /// Exclusive monitor (address) for LDXR/STXR.
    pub excl: Option<u64>,
    pub counts: [u64; class::COUNT],
    pub midr: u64,
}

#[inline(always)]
fn bits(i: u32, hi: u32, lo: u32) -> u32 {
    (i >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}
#[inline(always)]
fn sext(v: u64, width: u32) -> u64 {
    let s = 64 - width;
    (((v << s) as i64) >> s) as u64
}
#[inline(always)]
fn mask(width: u32) -> u64 {
    if width >= 64 {
        !0
    } else {
        (1u64 << width) - 1
    }
}

pub fn decode_bit_masks(n: u32, imms: u32, immr: u32, is64: bool) -> Option<u64> {
    let v = (n << 6) | (!imms & 0x3f);
    if v == 0 {
        return None;
    }
    let len = 31 - v.leading_zeros();
    if len < 1 {
        return None;
    }
    if !is64 && n == 1 {
        return None;
    }
    let levels = (1u32 << len) - 1;
    let s = imms & levels;
    let r = immr & levels;
    if s == levels {
        return None;
    }
    let esize = 1u32 << len;
    let welem: u64 = mask(s + 1);
    let emask = mask(esize);
    let elem = if r == 0 { welem } else { ((welem >> r) | (welem << (esize - r))) & emask };
    let mut res = elem;
    let mut e = esize;
    while e < 64 {
        res |= res << e;
        e *= 2;
    }
    if !is64 {
        res &= 0xffff_ffff;
    }
    Some(res)
}

impl Default for Cpu {
    fn default() -> Self {
        Cpu {
            x: [0; 32],
            pc: 0,
            n: false,
            z: false,
            c: false,
            v: false,
            q: [0; 32],
            fpcr: 0,
            fpsr: 0,
            tpidr: 0,
            excl: None,
            counts: [0; class::COUNT],
            midr: 0x414F_D0B1,
        }
    }
}

impl Cpu {
    #[inline(always)]
    pub fn r(&self, n: u32) -> u64 {
        if n == 31 {
            0
        } else {
            self.x[n as usize]
        }
    }
    #[inline(always)]
    pub fn rsp(&self, n: u32) -> u64 {
        self.x[n as usize]
    }
    #[inline(always)]
    pub fn w(&mut self, n: u32, v: u64) {
        if n != 31 {
            self.x[n as usize] = v;
        }
    }
    #[inline(always)]
    pub fn wsp(&mut self, n: u32, v: u64) {
        self.x[n as usize] = v;
    }
    #[inline(always)]
    fn wsf(&mut self, n: u32, v: u64, sf: bool) {
        self.w(n, if sf { v } else { v & 0xffff_ffff });
    }
    pub fn sp(&self) -> u64 {
        self.x[31]
    }
    pub fn nzcv(&self) -> u64 {
        ((self.n as u64) << 31) | ((self.z as u64) << 30) | ((self.c as u64) << 29) | ((self.v as u64) << 28)
    }
    pub fn set_nzcv(&mut self, f: u64) {
        self.n = f >> 31 & 1 != 0;
        self.z = f >> 30 & 1 != 0;
        self.c = f >> 29 & 1 != 0;
        self.v = f >> 28 & 1 != 0;
    }

    #[inline(always)]
    pub fn cond(&self, c: u32) -> bool {
        let r = match c >> 1 {
            0 => self.z,
            1 => self.c,
            2 => self.n,
            3 => self.v,
            4 => self.c && !self.z,
            5 => self.n == self.v,
            6 => !self.z && self.n == self.v,
            _ => true,
        };
        if c & 1 == 1 && c != 15 {
            !r
        } else {
            r
        }
    }

    #[inline(always)]
    fn add_flags(&mut self, x: u64, y: u64, carry: bool, sf: bool, setf: bool) -> u64 {
        if sf {
            let (r1, c1) = x.overflowing_add(y);
            let (r, c2) = r1.overflowing_add(carry as u64);
            if setf {
                self.n = (r as i64) < 0;
                self.z = r == 0;
                self.c = c1 | c2;
                self.v = ((x ^ r) & (y ^ r)) >> 63 != 0;
            }
            r
        } else {
            let (x, y) = (x as u32, y as u32);
            let (r1, c1) = x.overflowing_add(y);
            let (r, c2) = r1.overflowing_add(carry as u32);
            if setf {
                self.n = (r as i32) < 0;
                self.z = r == 0;
                self.c = c1 | c2;
                self.v = ((x ^ r) & (y ^ r)) >> 31 != 0;
            }
            r as u64
        }
    }

    #[inline(always)]
    fn shift(v: u64, ty: u32, amt: u32, sf: bool) -> u64 {
        if sf {
            match ty {
                0 => v << amt,
                1 => v >> amt,
                2 => ((v as i64) >> amt) as u64,
                _ => v.rotate_right(amt),
            }
        } else {
            let v = v as u32;
            (match ty {
                0 => v << amt,
                1 => v >> amt,
                2 => ((v as i32) >> amt) as u32,
                _ => v.rotate_right(amt),
            }) as u64
        }
    }

    #[inline(always)]
    fn extend(v: u64, option: u32, shift: u32) -> u64 {
        let e = match option {
            0 => v & 0xff,
            1 => v & 0xffff,
            2 => v & 0xffff_ffff,
            3 => v,
            4 => sext(v & 0xff, 8),
            5 => sext(v & 0xffff, 16),
            6 => sext(v & 0xffff_ffff, 32),
            _ => v,
        };
        e << shift
    }

    /// Runs until an exit condition or `budget` instructions have executed.
    /// Returns the exit reason and the number of instructions executed.
    pub fn run(&mut self, mem: &mut Mem, budget: u64) -> (Exit, u64) {
        let mut done = 0u64;
        while done < budget {
            let pc = self.pc;
            let insn = match mem.r32(pc) {
                Ok(i) => i,
                Err(f) => return (Exit::Fault(f), done),
            };
            done += 1;
            match self.step(mem, insn) {
                Ok(()) => {}
                Err(e) => {
                    return (e, done);
                }
            }
        }
        (Exit::Budget, done)
    }

    #[inline(always)]
    fn step(&mut self, mem: &mut Mem, i: u32) -> Result<(), Exit> {
        let op0 = bits(i, 28, 25);
        match op0 {
            0b1000 | 0b1001 => self.dp_imm(i),
            0b1010 | 0b1011 => self.branch_sys(mem, i),
            0b0100 | 0b0110 | 0b1100 | 0b1110 => self.ldst(mem, i),
            0b0101 | 0b1101 => self.dp_reg(i),
            0b0111 | 0b1111 => {
                self.counts[class::SIMD] += 1;
                self.simd(i)?;
                self.pc += 4;
                Ok(())
            }
            _ => Err(Exit::Undefined(i)),
        }
    }

    fn dp_imm(&mut self, i: u32) -> Result<(), Exit> {
        self.counts[class::ALU] += 1;
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let sf = i >> 31 == 1;
        match bits(i, 25, 23) {
            0b000 | 0b001 => {
                // ADR / ADRP
                let imm = sext(((bits(i, 23, 5) << 2) | bits(i, 30, 29)) as u64, 21);
                let v = if i >> 31 == 1 {
                    (self.pc & !0xfff).wrapping_add(imm << 12)
                } else {
                    self.pc.wrapping_add(imm)
                };
                self.w(rd, v);
            }
            0b010 => {
                // ADD/SUB immediate
                let mut imm = bits(i, 21, 10) as u64;
                if bits(i, 22, 22) == 1 {
                    imm <<= 12;
                }
                let sub = bits(i, 30, 30) == 1;
                let setf = bits(i, 29, 29) == 1;
                let x = self.rsp(rn);
                let r = if sub {
                    self.add_flags(x, !imm, true, sf, setf)
                } else {
                    self.add_flags(x, imm, false, sf, setf)
                };
                let r = if sf { r } else { r & 0xffff_ffff };
                if setf {
                    self.w(rd, r)
                } else {
                    self.wsp(rd, r)
                }
            }
            0b100 => {
                // logical immediate
                let imm = decode_bit_masks(bits(i, 22, 22), bits(i, 15, 10), bits(i, 21, 16), sf)
                    .ok_or(Exit::Undefined(i))?;
                let x = self.r(rn);
                let opc = bits(i, 30, 29);
                let r = match opc {
                    0 | 3 => x & imm,
                    1 => x | imm,
                    _ => x ^ imm,
                };
                let r = if sf { r } else { r & 0xffff_ffff };
                if opc == 3 {
                    self.set_nz(r, sf);
                    self.c = false;
                    self.v = false;
                    self.w(rd, r);
                } else {
                    self.wsp(rd, r);
                }
            }
            0b101 => {
                // move wide
                let hw = bits(i, 22, 21) * 16;
                let imm = (bits(i, 20, 5) as u64) << hw;
                let r = match bits(i, 30, 29) {
                    0 => !imm,
                    2 => imm,
                    3 => (self.r(rd) & !(0xffffu64 << hw)) | imm,
                    _ => return Err(Exit::Undefined(i)),
                };
                self.wsf(rd, r, sf);
            }
            0b110 => {
                // bitfield
                let immr = bits(i, 21, 16);
                let imms = bits(i, 15, 10);
                let size = if sf { 64 } else { 32 };
                let src = self.r(rn) & mask(size);
                let opc = bits(i, 30, 29);
                let r = if imms >= immr {
                    let width = imms - immr + 1;
                    let field = (src >> immr) & mask(width);
                    match opc {
                        0 => sext(field, width) & mask(size),
                        1 => (self.r(rd) & !mask(width)) | field,
                        2 => field,
                        _ => return Err(Exit::Undefined(i)),
                    }
                } else {
                    let width = imms + 1;
                    let pos = size - immr;
                    let field = src & mask(width);
                    match opc {
                        0 => (sext(field, width) << pos) & mask(size),
                        1 => (self.r(rd) & !(mask(width) << pos)) | (field << pos),
                        2 => field << pos,
                        _ => return Err(Exit::Undefined(i)),
                    }
                };
                self.wsf(rd, r, sf);
            }
            0b111 => {
                // EXTR
                let rm = bits(i, 20, 16);
                let lsb = bits(i, 15, 10);
                let r = if sf {
                    if lsb == 0 {
                        self.r(rm)
                    } else {
                        (self.r(rm) >> lsb) | (self.r(rn) << (64 - lsb))
                    }
                } else {
                    let v = ((self.r(rn) & 0xffff_ffff) << 32) | (self.r(rm) & 0xffff_ffff);
                    (v >> lsb) & 0xffff_ffff
                };
                self.wsf(rd, r, sf);
            }
            _ => return Err(Exit::Undefined(i)),
        }
        self.pc += 4;
        Ok(())
    }

    #[inline(always)]
    fn set_nz(&mut self, r: u64, sf: bool) {
        if sf {
            self.n = (r as i64) < 0;
            self.z = r == 0;
        } else {
            self.n = (r as i32) < 0;
            self.z = (r as u32) == 0;
        }
    }

    fn branch_sys(&mut self, mem: &mut Mem, i: u32) -> Result<(), Exit> {
        self.counts[class::BRANCH] += 1;
        if i & 0x7C00_0000 == 0x1400_0000 {
            let off = sext(bits(i, 25, 0) as u64, 26) << 2;
            if i >> 31 == 1 {
                self.x[30] = self.pc + 4;
            }
            self.pc = self.pc.wrapping_add(off);
            return Ok(());
        }
        if i & 0x7E00_0000 == 0x3400_0000 {
            let rt = bits(i, 4, 0);
            let v = if i >> 31 == 1 { self.r(rt) } else { self.r(rt) & 0xffff_ffff };
            let nz = bits(i, 24, 24) == 1;
            if (v != 0) == nz {
                self.pc = self.pc.wrapping_add(sext(bits(i, 23, 5) as u64, 19) << 2);
            } else {
                self.pc += 4;
            }
            return Ok(());
        }
        if i & 0x7E00_0000 == 0x3600_0000 {
            let rt = bits(i, 4, 0);
            let b = (bits(i, 31, 31) << 5) | bits(i, 23, 19);
            let set = (self.r(rt) >> b) & 1 == 1;
            if set == (bits(i, 24, 24) == 1) {
                self.pc = self.pc.wrapping_add(sext(bits(i, 18, 5) as u64, 14) << 2);
            } else {
                self.pc += 4;
            }
            return Ok(());
        }
        if i & 0xFF00_0010 == 0x5400_0000 {
            if self.cond(bits(i, 3, 0)) {
                self.pc = self.pc.wrapping_add(sext(bits(i, 23, 5) as u64, 19) << 2);
            } else {
                self.pc += 4;
            }
            return Ok(());
        }
        if i & 0xFE00_0000 == 0xD600_0000 {
            // branch to register (BR, BLR, RET and their PAC forms; PAC is ignored)
            let opc = bits(i, 24, 21);
            let rn = bits(i, 9, 5);
            let target = self.r(rn);
            match opc {
                0b0000 | 0b1000 => {}
                0b0001 | 0b1001 => self.x[30] = self.pc + 4,
                0b0010 => {}
                _ => return Err(Exit::Undefined(i)),
            }
            if opc == 0b0010 && bits(i, 11, 10) != 0 {
                // RETAA / RETAB use x30
                self.pc = self.x[30];
            } else {
                self.pc = target;
            }
            return Ok(());
        }
        if i & 0xFFE0_001F == 0xD400_0001 {
            self.counts[class::SYS] += 1;
            self.pc += 4;
            return Err(Exit::Svc(bits(i, 20, 5) as u16));
        }
        if i & 0xFFE0_001F == 0xD420_0000 {
            return Err(Exit::Brk(bits(i, 20, 5) as u16));
        }
        if i & 0xFFC0_0000 == 0xD500_0000 {
            self.counts[class::SYS] += 1;
            return self.system(mem, i);
        }
        Err(Exit::Undefined(i))
    }

    fn system(&mut self, mem: &mut Mem, i: u32) -> Result<(), Exit> {
        if i & 0xFFFF_F01F == 0xD503_201F {
            // hints: NOP, YIELD, WFE, BTI, PACIASP, AUTIASP, ...
            self.pc += 4;
            return Ok(());
        }
        if i & 0xFFFF_F01F == 0xD503_301F {
            // barriers; CLREX clears the exclusive monitor
            if bits(i, 7, 5) == 2 {
                self.excl = None;
            }
            self.pc += 4;
            return Ok(());
        }
        if i & 0xFFF8_F01F == 0xD500_401F {
            // MSR (immediate) to PSTATE fields: ignored
            self.pc += 4;
            return Ok(());
        }
        let key = bits(i, 19, 5);
        let rt = bits(i, 4, 0);
        if i & 0xFFF0_0000 == 0xD530_0000 {
            let v = match key {
                0x5E82 => self.tpidr,
                0x5E83 => 0, // TPIDRRO_EL0
                0x5A10 => self.nzcv(),
                0x5A20 => self.fpcr,
                0x5A21 => self.fpsr,
                0x5807 => 0x10, // DCZID: DC ZVA prohibited
                0x5801 => 0x8444_C004,
                0x5F02 | 0x5F01 => self.counts.iter().sum::<u64>() / 32, // CNTVCT ~ 62.5 MHz at 2 GHz
                0x5F00 => 62_500_000,
                0x4000 => self.midr,
                0x4005 => 0x8000_0000, // MPIDR
                _ => 0,
            };
            self.w(rt, v);
            self.pc += 4;
            return Ok(());
        }
        if i & 0xFFF0_0000 == 0xD510_0000 {
            let v = self.r(rt);
            match key {
                0x5E82 => self.tpidr = v,
                0x5A10 => self.set_nzcv(v),
                0x5A20 => self.fpcr = v,
                0x5A21 => self.fpsr = v,
                _ => {}
            }
            self.pc += 4;
            return Ok(());
        }
        if i & 0xFFF8_0000 == 0xD508_0000 {
            // SYS: DC/IC maintenance. DC ZVA zeroes 64 bytes.
            let op1 = bits(i, 18, 16);
            let crn = bits(i, 15, 12);
            let crm = bits(i, 11, 8);
            let op2 = bits(i, 7, 5);
            if op1 == 3 && crn == 7 && crm == 4 && op2 == 1 {
                let a = self.r(rt) & !63;
                mem.fill(a, 0, 64)?;
            }
            self.pc += 4;
            return Ok(());
        }
        Err(Exit::Undefined(i))
    }

    fn dp_reg(&mut self, i: u32) -> Result<(), Exit> {
        let rd = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let rm = bits(i, 20, 16);
        let sf = i >> 31 == 1;
        if i & 0x1F00_0000 == 0x0A00_0000 {
            self.counts[class::ALU] += 1;
            let amt = bits(i, 15, 10);
            let mut y = Self::shift(self.r(rm), bits(i, 23, 22), amt, sf);
            if bits(i, 21, 21) == 1 {
                y = !y;
            }
            let x = self.r(rn);
            let opc = bits(i, 30, 29);
            let r = match opc {
                0 | 3 => x & y,
                1 => x | y,
                _ => x ^ y,
            };
            let r = if sf { r } else { r & 0xffff_ffff };
            if opc == 3 {
                self.set_nz(r, sf);
                self.c = false;
                self.v = false;
            }
            self.w(rd, r);
        } else if i & 0x1F20_0000 == 0x0B00_0000 {
            self.counts[class::ALU] += 1;
            let y = Self::shift(self.r(rm), bits(i, 23, 22), bits(i, 15, 10), sf);
            let x = self.r(rn);
            let setf = bits(i, 29, 29) == 1;
            let r = if bits(i, 30, 30) == 1 {
                self.add_flags(x, !y, true, sf, setf)
            } else {
                self.add_flags(x, y, false, sf, setf)
            };
            self.wsf(rd, r, sf);
        } else if i & 0x1F20_0000 == 0x0B20_0000 {
            self.counts[class::ALU] += 1;
            let y = Self::extend(self.r(rm), bits(i, 15, 13), bits(i, 12, 10));
            let x = self.rsp(rn);
            let setf = bits(i, 29, 29) == 1;
            let r = if bits(i, 30, 30) == 1 {
                self.add_flags(x, !y, true, sf, setf)
            } else {
                self.add_flags(x, y, false, sf, setf)
            };
            let r = if sf { r } else { r & 0xffff_ffff };
            if setf {
                self.w(rd, r)
            } else {
                self.wsp(rd, r)
            }
        } else if i & 0x1FE0_FC00 == 0x1A00_0000 {
            self.counts[class::ALU] += 1;
            let x = self.r(rn);
            let y = self.r(rm);
            let setf = bits(i, 29, 29) == 1;
            let c = self.c;
            let r = if bits(i, 30, 30) == 1 {
                self.add_flags(x, !y, c, sf, setf)
            } else {
                self.add_flags(x, y, c, sf, setf)
            };
            self.wsf(rd, r, sf);
        } else if i & 0x1FE0_0000 == 0x1A40_0000 && bits(i, 10, 10) == 0 && bits(i, 4, 4) == 0 {
            // CCMN / CCMP (register or immediate)
            self.counts[class::ALU] += 1;
            if self.cond(bits(i, 15, 12)) {
                let x = self.r(rn);
                let y = if bits(i, 11, 11) == 1 { rm as u64 } else { self.r(rm) };
                if bits(i, 30, 30) == 1 {
                    self.add_flags(x, !y, true, sf, true);
                } else {
                    self.add_flags(x, y, false, sf, true);
                }
            } else {
                self.set_nzcv((bits(i, 3, 0) as u64) << 28);
            }
        } else if i & 0x1FE0_0000 == 0x1A80_0000 {
            self.counts[class::ALU] += 1;
            let r = if self.cond(bits(i, 15, 12)) {
                self.r(rn)
            } else {
                let y = self.r(rm);
                match (bits(i, 30, 30), bits(i, 11, 10)) {
                    (0, 0) => y,
                    (0, 1) => y.wrapping_add(1),
                    (1, 0) => !y,
                    (1, 1) => y.wrapping_neg(),
                    _ => return Err(Exit::Undefined(i)),
                }
            };
            self.wsf(rd, r, sf);
        } else if i & 0x5FE0_0000 == 0x1AC0_0000 {
            let x = self.r(rn);
            let y = self.r(rm);
            let opc = bits(i, 15, 10);
            let r = match opc {
                2 | 3 => {
                    self.counts[class::DIV] += 1;
                    if sf {
                        if y == 0 {
                            0
                        } else if opc == 2 {
                            x / y
                        } else {
                            (x as i64).wrapping_div(y as i64) as u64
                        }
                    } else {
                        let (x, y) = (x as u32, y as u32);
                        if y == 0 {
                            0
                        } else if opc == 2 {
                            (x / y) as u64
                        } else {
                            (x as i32).wrapping_div(y as i32) as u32 as u64
                        }
                    }
                }
                8..=11 => {
                    self.counts[class::ALU] += 1;
                    let amt = (y % if sf { 64 } else { 32 }) as u32;
                    Self::shift(x, opc - 8, amt, sf)
                }
                16..=23 => {
                    self.counts[class::ALU] += 1;
                    crc32(opc, x, y)
                }
                _ => return Err(Exit::Undefined(i)),
            };
            self.wsf(rd, r, sf);
        } else if i & 0x5FE0_0000 == 0x5AC0_0000 {
            self.counts[class::ALU] += 1;
            let x = self.r(rn);
            let opc = bits(i, 15, 10);
            let r = if sf {
                match opc {
                    0 => x.reverse_bits(),
                    1 => {
                        let a = (x & 0x00ff_00ff_00ff_00ff) << 8;
                        let b = (x >> 8) & 0x00ff_00ff_00ff_00ff;
                        a | b
                    }
                    2 => {
                        let lo = (x as u32).swap_bytes() as u64;
                        let hi = ((x >> 32) as u32).swap_bytes() as u64;
                        (hi << 32) | lo
                    }
                    3 => x.swap_bytes(),
                    4 => x.leading_zeros() as u64,
                    5 => ((x ^ ((x as i64 >> 1) as u64)).leading_zeros() as u64).saturating_sub(1).min(63),
                    _ => return Err(Exit::Undefined(i)),
                }
            } else {
                let x = x as u32;
                (match opc {
                    0 => x.reverse_bits(),
                    1 => ((x & 0x00ff_00ff) << 8) | ((x >> 8) & 0x00ff_00ff),
                    2 => x.swap_bytes(),
                    4 => x.leading_zeros(),
                    5 => (x ^ ((x as i32 >> 1) as u32)).leading_zeros().saturating_sub(1).min(31),
                    _ => return Err(Exit::Undefined(i)),
                }) as u64
            };
            self.wsf(rd, r, sf);
        } else if i & 0x1F00_0000 == 0x1B00_0000 {
            self.counts[class::MUL] += 1;
            let ra = bits(i, 14, 10);
            let x = self.r(rn);
            let y = self.r(rm);
            let a = self.r(ra);
            let o0 = bits(i, 15, 15);
            let r = match bits(i, 23, 21) {
                0 => {
                    let p = x.wrapping_mul(y);
                    if o0 == 0 {
                        a.wrapping_add(p)
                    } else {
                        a.wrapping_sub(p)
                    }
                }
                1 => {
                    let p = (x as i32 as i64).wrapping_mul(y as i32 as i64) as u64;
                    if o0 == 0 {
                        a.wrapping_add(p)
                    } else {
                        a.wrapping_sub(p)
                    }
                }
                2 => (((x as i64 as i128) * (y as i64 as i128)) >> 64) as u64,
                5 => {
                    let p = (x as u32 as u64).wrapping_mul(y as u32 as u64);
                    if o0 == 0 {
                        a.wrapping_add(p)
                    } else {
                        a.wrapping_sub(p)
                    }
                }
                6 => (((x as u128) * (y as u128)) >> 64) as u64,
                _ => return Err(Exit::Undefined(i)),
            };
            self.wsf(rd, r, sf);
        } else {
            return Err(Exit::Undefined(i));
        }
        self.pc += 4;
        Ok(())
    }

    // ---------------------------------------------------------------- loads/stores

    #[inline(always)]
    fn load_sized(mem: &Mem, a: u64, size: u32) -> Result<u64, Fault> {
        Ok(match size {
            0 => mem.r8(a)? as u64,
            1 => mem.r16(a)? as u64,
            2 => mem.r32(a)? as u64,
            _ => mem.r64(a)?,
        })
    }
    #[inline(always)]
    fn store_sized(mem: &mut Mem, a: u64, size: u32, v: u64) -> Result<(), Fault> {
        match size {
            0 => mem.w8(a, v as u8),
            1 => mem.w16(a, v as u16),
            2 => mem.w32(a, v as u32),
            _ => mem.w64(a, v),
        }
    }
    #[inline(always)]
    fn vload(&mut self, mem: &Mem, a: u64, scale: u32, rt: u32) -> Result<(), Fault> {
        self.q[rt as usize] = match scale {
            0 => mem.r8(a)? as u128,
            1 => mem.r16(a)? as u128,
            2 => mem.r32(a)? as u128,
            3 => mem.r64(a)? as u128,
            _ => mem.r128(a)?,
        };
        Ok(())
    }
    #[inline(always)]
    fn vstore(&self, mem: &mut Mem, a: u64, scale: u32, rt: u32) -> Result<(), Fault> {
        let v = self.q[rt as usize];
        match scale {
            0 => mem.w8(a, v as u8),
            1 => mem.w16(a, v as u16),
            2 => mem.w32(a, v as u32),
            3 => mem.w64(a, v as u64),
            _ => mem.w128(a, v),
        }
    }

    /// Performs a GP load or store of `size` with load-kind `opc`.
    #[inline(always)]
    fn ldst_gp(&mut self, mem: &mut Mem, a: u64, size: u32, opc: u32, rt: u32) -> Result<(), Exit> {
        match opc {
            0 => {
                self.counts[class::STORE] += 1;
                Self::store_sized(mem, a, size, self.r(rt))?
            }
            1 => {
                self.counts[class::LOAD] += 1;
                let v = Self::load_sized(mem, a, size)?;
                self.w(rt, v);
            }
            2 => {
                if size == 3 {
                    // PRFM
                    self.counts[class::LOAD] += 1;
                    return Ok(());
                }
                self.counts[class::LOAD] += 1;
                let v = Self::load_sized(mem, a, size)?;
                self.w(rt, sext(v, 8 << size));
            }
            _ => {
                self.counts[class::LOAD] += 1;
                let v = Self::load_sized(mem, a, size)?;
                self.w(rt, sext(v, 8 << size) & 0xffff_ffff);
            }
        }
        Ok(())
    }

    fn ldst(&mut self, mem: &mut Mem, i: u32) -> Result<(), Exit> {
        let rt = bits(i, 4, 0);
        let rn = bits(i, 9, 5);
        let vbit = bits(i, 26, 26) == 1;
        // load/store register (unsigned offset)
        if i & 0x3B00_0000 == 0x3900_0000 {
            let size = bits(i, 31, 30);
            let opc = bits(i, 23, 22);
            if vbit {
                let scale = if opc & 2 != 0 { 4 } else { size };
                let a = self.rsp(rn).wrapping_add((bits(i, 21, 10) as u64) << scale);
                if opc & 1 == 1 {
                    self.counts[class::LOAD] += 1;
                    self.vload(mem, a, scale, rt)?;
                } else {
                    self.counts[class::STORE] += 1;
                    self.vstore(mem, a, scale, rt)?;
                }
            } else {
                let a = self.rsp(rn).wrapping_add((bits(i, 21, 10) as u64) << size);
                self.ldst_gp(mem, a, size, opc, rt)?;
            }
            self.pc += 4;
            return Ok(());
        }
        if i & 0x3B00_0000 == 0x3800_0000 {
            let size = bits(i, 31, 30);
            let opc = bits(i, 23, 22);
            if bits(i, 21, 21) == 0 {
                // imm9: unscaled / post / pre / unprivileged
                let imm = sext(bits(i, 20, 12) as u64, 9);
                let mode = bits(i, 11, 10);
                let base = self.rsp(rn);
                let a = if mode == 1 { base } else { base.wrapping_add(imm) };
                if vbit {
                    let scale = if opc & 2 != 0 { 4 } else { size };
                    if opc & 1 == 1 {
                        self.counts[class::LOAD] += 1;
                        self.vload(mem, a, scale, rt)?;
                    } else {
                        self.counts[class::STORE] += 1;
                        self.vstore(mem, a, scale, rt)?;
                    }
                } else {
                    self.ldst_gp(mem, a, size, opc, rt)?;
                }
                if mode == 1 || mode == 3 {
                    self.wsp(rn, base.wrapping_add(imm));
                }
                self.pc += 4;
                return Ok(());
            }
            match bits(i, 11, 10) {
                2 => {
                    // register offset
                    let option = bits(i, 15, 13);
                    let s = bits(i, 12, 12);
                    let scale = if vbit && opc & 2 != 0 { 4 } else { size };
                    let off = Self::extend(self.r(bits(i, 20, 16)), option, if s == 1 { scale } else { 0 });
                    let a = self.rsp(rn).wrapping_add(off);
                    if vbit {
                        if opc & 1 == 1 {
                            self.counts[class::LOAD] += 1;
                            self.vload(mem, a, scale, rt)?;
                        } else {
                            self.counts[class::STORE] += 1;
                            self.vstore(mem, a, scale, rt)?;
                        }
                    } else {
                        self.ldst_gp(mem, a, size, opc, rt)?;
                    }
                    self.pc += 4;
                    return Ok(());
                }
                0 if !vbit => {
                    // LSE atomic memory operations
                    self.counts[class::ATOMIC] += 1;
                    let rs = bits(i, 20, 16);
                    let o3 = bits(i, 15, 15);
                    let aop = bits(i, 14, 12);
                    let a = self.rsp(rn);
                    let old = Self::load_sized(mem, a, size)?;
                    let s = self.r(rs) & mask(8 << size);
                    let w = 8u32 << size;
                    let new = if o3 == 1 {
                        if aop != 0 {
                            return Err(Exit::Undefined(i));
                        }
                        s
                    } else {
                        match aop {
                            0 => old.wrapping_add(s),
                            1 => old & !s,
                            2 => old ^ s,
                            3 => old | s,
                            4 => {
                                if (sext(old, w) as i64) > (sext(s, w) as i64) {
                                    old
                                } else {
                                    s
                                }
                            }
                            5 => {
                                if (sext(old, w) as i64) < (sext(s, w) as i64) {
                                    old
                                } else {
                                    s
                                }
                            }
                            6 => old.max(s),
                            _ => old.min(s),
                        }
                    };
                    Self::store_sized(mem, a, size, new)?;
                    self.w(rt, old);
                    self.excl = None;
                    self.pc += 4;
                    return Ok(());
                }
                _ => return Err(Exit::Undefined(i)),
            }
        }
        // load/store pair
        if i & 0x3A00_0000 == 0x2800_0000 {
            let opc = bits(i, 31, 30);
            let mode = bits(i, 24, 23);
            let load = bits(i, 22, 22) == 1;
            let rt2 = bits(i, 14, 10);
            let base = self.rsp(rn);
            if vbit {
                let scale = 2 + opc;
                let off = sext(bits(i, 21, 15) as u64, 7) << scale;
                let a = if mode == 1 { base } else { base.wrapping_add(off) };
                let step = 1u64 << scale;
                if load {
                    self.counts[class::LOAD] += 2;
                    self.vload(mem, a, scale, rt)?;
                    self.vload(mem, a + step, scale, rt2)?;
                } else {
                    self.counts[class::STORE] += 2;
                    self.vstore(mem, a, scale, rt)?;
                    self.vstore(mem, a + step, scale, rt2)?;
                }
                if mode == 1 || mode == 3 {
                    self.wsp(rn, base.wrapping_add(off));
                }
            } else {
                let (scale, signed) = match opc {
                    0 => (2, false),
                    1 => (2, true),
                    2 => (3, false),
                    _ => return Err(Exit::Undefined(i)),
                };
                let off = sext(bits(i, 21, 15) as u64, 7) << scale;
                let a = if mode == 1 { base } else { base.wrapping_add(off) };
                let step = 1u64 << scale;
                if load {
                    self.counts[class::LOAD] += 2;
                    let mut v1 = Self::load_sized(mem, a, scale)?;
                    let mut v2 = Self::load_sized(mem, a + step, scale)?;
                    if signed {
                        v1 = sext(v1, 32);
                        v2 = sext(v2, 32);
                    }
                    self.w(rt, v1);
                    self.w(rt2, v2);
                } else {
                    self.counts[class::STORE] += 2;
                    Self::store_sized(mem, a, scale, self.r(rt))?;
                    Self::store_sized(mem, a + step, scale, self.r(rt2))?;
                }
                if mode == 1 || mode == 3 {
                    self.wsp(rn, base.wrapping_add(off));
                }
            }
            self.pc += 4;
            return Ok(());
        }
        // load literal
        if i & 0x3B00_0000 == 0x1800_0000 {
            self.counts[class::LOAD] += 1;
            let a = self.pc.wrapping_add(sext(bits(i, 23, 5) as u64, 19) << 2);
            let opc = bits(i, 31, 30);
            if vbit {
                self.vload(mem, a, 2 + opc, rt)?;
            } else {
                match opc {
                    0 => {
                        let v = mem.r32(a)? as u64;
                        self.w(rt, v)
                    }
                    1 => {
                        let v = mem.r64(a)?;
                        self.w(rt, v)
                    }
                    2 => {
                        let v = sext(mem.r32(a)? as u64, 32);
                        self.w(rt, v)
                    }
                    _ => {}
                }
            }
            self.pc += 4;
            return Ok(());
        }
        // exclusive / ordered / compare-and-swap
        if i & 0x3F00_0000 == 0x0800_0000 {
            self.counts[class::ATOMIC] += 1;
            let size = bits(i, 31, 30);
            let o2 = bits(i, 23, 23);
            let l = bits(i, 22, 22);
            let o1 = bits(i, 21, 21);
            let rs = bits(i, 20, 16);
            let rt2 = bits(i, 14, 10);
            let a = self.rsp(rn);
            match (o2, o1) {
                (0, 0) => {
                    if l == 1 {
                        let v = Self::load_sized(mem, a, size)?;
                        self.excl = Some(a);
                        self.w(rt, v);
                    } else {
                        if self.excl == Some(a) {
                            Self::store_sized(mem, a, size, self.r(rt))?;
                            self.w(rs, 0);
                        } else {
                            self.w(rs, 1);
                        }
                        self.excl = None;
                    }
                }
                (0, 1) => {
                    // LDXP / STXP
                    let sc = if size & 1 == 1 { 3 } else { 2 };
                    let step = 1u64 << sc;
                    if l == 1 {
                        let v1 = Self::load_sized(mem, a, sc)?;
                        let v2 = Self::load_sized(mem, a + step, sc)?;
                        self.excl = Some(a);
                        self.w(rt, v1);
                        self.w(rt2, v2);
                    } else {
                        if self.excl == Some(a) {
                            Self::store_sized(mem, a, sc, self.r(rt))?;
                            Self::store_sized(mem, a + step, sc, self.r(rt2))?;
                            self.w(rs, 0);
                        } else {
                            self.w(rs, 1);
                        }
                        self.excl = None;
                    }
                }
                (1, 0) => {
                    // LDAR / STLR (and LDLAR / STLLR)
                    if l == 1 {
                        let v = Self::load_sized(mem, a, size)?;
                        self.w(rt, v);
                    } else {
                        Self::store_sized(mem, a, size, self.r(rt))?;
                    }
                }
                _ => {
                    // CAS family (size encodes width); CASP when size is 0/1 and bit 23..21 = 001 handled loosely
                    let cmp = self.r(rs) & mask(8 << size);
                    let old = Self::load_sized(mem, a, size)?;
                    if old == cmp {
                        Self::store_sized(mem, a, size, self.r(rt))?;
                    }
                    self.w(rs, old);
                    self.excl = None;
                }
            }
            self.pc += 4;
            return Ok(());
        }
        if i & 0xBF80_0000 == 0x0C00_0000 || i & 0xBF80_0000 == 0x0C80_0000 {
            self.simd_ldst_multi(mem, i)?;
            self.pc += 4;
            return Ok(());
        }
        if i & 0xBF80_0000 == 0x0D00_0000 || i & 0xBF80_0000 == 0x0D80_0000 {
            self.simd_ldst_single(mem, i)?;
            self.pc += 4;
            return Ok(());
        }
        Err(Exit::Undefined(i))
    }
}

fn crc32(opc: u32, acc: u64, val: u64) -> u64 {
    let c = opc & 4 != 0;
    let size = opc & 3;
    let poly: u32 = if c { 0x82F6_3B78 } else { 0xEDB8_8320 };
    let mut crc = acc as u32;
    let nbytes = 1 << size;
    for b in 0..nbytes {
        crc ^= ((val >> (8 * b)) & 0xff) as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ poly } else { crc >> 1 };
        }
    }
    crc as u64
}
