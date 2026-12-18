//! The emulated process: guest memory, green threads with per-thread virtual
//! time, the Linux system-call layer and the hook into high-level emulation.

use crate::cpu::{class, Cpu, Exit};
use crate::elf::Elf;
use crate::mem::{Fault, Mem};
use crate::profile::Profile;
use std::collections::VecDeque;
use std::io::Write;

pub const MEM_SIZE: u64 = 4 << 30;
pub const PIE_BASE: u64 = 0x1000_0000;
pub const HLE_CODE: u64 = 0x0800_0000;
pub const HLE_CODE_SIZE: u64 = 0x10_0000;
pub const HLE_DATA: u64 = 0x0810_0000;
pub const HLE_DATA_SIZE: u64 = 0x0F0_0000;
pub const LIB_BASE: u64 = 0x2000_0000;
pub const MMAP_BASE: u64 = 0x6000_0000;
pub const MMAP_END: u64 = 0xF000_0000;
pub const STACK_TOP: u64 = 0xFFF0_0000;
pub const STACK_SIZE: u64 = 8 << 20;
/// `svc #RETURN_SVC` marks a return from a guest function called by the host.
pub const RETURN_SVC: u16 = 0xFFFF;

pub const ENOENT: i64 = 2;
pub const EFAULT: i64 = 14;
pub const EACCES: i64 = 13;
pub const EEXIST: i64 = 17;
pub const EBADF: i64 = 9;
pub const EAGAIN: i64 = 11;
pub const ENOMEM: i64 = 12;
pub const EINVAL: i64 = 22;
pub const ENOSYS: i64 = 38;
pub const ETIMEDOUT: i64 = 110;
pub const ENOTTY: i64 = 25;
pub const ESPIPE: i64 = 29;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ThreadState {
    Runnable,
    Futex { addr: u64, deadline: Option<f64> },
    Sleep { until: f64 },
    Join { tid: u32 },
    /// Blocked in ppoll; the syscall is restarted when woken.
    Poll { deadline: Option<f64> },
    Exited,
}

pub struct Thread {
    pub tid: u32,
    pub cpu: Cpu,
    pub state: ThreadState,
    /// Virtual device time of this thread, in nanoseconds.
    pub vtime: f64,
    /// CPU cluster this thread runs on (0 = fastest).
    pub core: usize,
    /// Device time spent computing (not sleeping), ns.
    pub busy_ns: f64,
    pub clear_tid: u64,
    accounted: [u64; class::COUNT],
    pub name: String,
    /// Result of a pthread-style thread (HLE threads).
    pub retval: u64,
    pub detached: bool,
    /// Absolute deadline of an in-progress ppoll (restarted syscall).
    pub poll_deadline: Option<f64>,
}

pub enum Fd {
    Stdin,
    Stdout,
    Stderr,
    File { data: std::rc::Rc<Vec<u8>>, pos: usize, path: String },
    Writable { file: std::fs::File },
    Pipe { id: usize, write: bool },
    Null,
}

pub type HleFn = fn(&mut Machine) -> Result<(), String>;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClockMode {
    Virtual,
    Host,
}

#[derive(Debug)]
pub enum Stop {
    Exited(i32),
    Budget,
    Deadlock,
    Crash(String),
    /// The host asked to stop (e.g. frame target reached).
    Paused,
}

pub struct Machine {
    pub mem: Mem,
    pub profile: Profile,
    pub threads: Vec<Thread>,
    pub cur: usize,
    next_tid: u32,
    pub brk_start: u64,
    pub brk: u64,
    free_ranges: Vec<(u64, u64)>,
    pub fds: Vec<Option<Fd>>,
    pipes: Vec<VecDeque<u8>>,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub echo_stdout: bool,
    pub clock: ClockMode,
    host_start: std::time::Instant,
    epoch_ns: f64,
    pub rootfs: Option<std::path::PathBuf>,
    pub hle_table: Vec<(String, HleFn)>,
    pub hle_code_next: u64,
    pub hle_data_next: u64,
    pub total_insns: u64,
    pub stop_request: bool,
    pub trace_syscalls: bool,
    /// Thread that ran the last slice; switching threads clears the exclusive
    /// monitor, as the Linux kernel does on a context switch, so an LDXR/STXR
    /// pair that another thread interrupted fails and retries.
    last_ran: usize,
    pub trace_files: bool,
    pub trace_futex: Option<(u64, u64)>,
    pub mapped_bytes: u64,
    pub peak_mapped: u64,
    pub ext: Option<Box<dyn std::any::Any>>,
    pub log: Vec<String>,
    /// Pending host->guest call nesting depth.
    pub call_depth: u32,
    pub slice: u64,
    /// Index of the HLE function being called (for shared stubs).
    pub hle_cur: u16,
    /// Model thermal throttling of the fast cores.
    pub thermal: bool,
    /// Lowest clock factor applied so far (1.0 = never throttled).
    pub min_freq_factor: f64,
}

fn errno(e: i64) -> u64 {
    (-e) as u64
}

impl Machine {
    pub fn new(profile: Profile) -> Machine {
        let mut m = Machine {
            mem: Mem::new(MEM_SIZE),
            profile,
            threads: Vec::new(),
            cur: 0,
            next_tid: 1000,
            brk_start: 0,
            brk: 0,
            free_ranges: vec![(MMAP_BASE, MMAP_END - MMAP_BASE)],
            fds: vec![Some(Fd::Stdin), Some(Fd::Stdout), Some(Fd::Stderr)],
            pipes: Vec::new(),
            exit_code: None,
            stdout: Vec::new(),
            echo_stdout: true,
            clock: ClockMode::Virtual,
            host_start: std::time::Instant::now(),
            epoch_ns: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as f64)
                .unwrap_or(0.0),
            rootfs: None,
            hle_table: Vec::new(),
            hle_code_next: HLE_CODE,
            hle_data_next: HLE_DATA,
            total_insns: 0,
            stop_request: false,
            trace_syscalls: std::env::var("FERRODROID_TRACE").is_ok(),
            last_ran: usize::MAX,
            trace_files: std::env::var("FERRODROID_TRACE_FILES").is_ok(),
            trace_futex: std::env::var("FERRODROID_TRACE_FUTEX").ok().and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((u64::from_str_radix(a.trim_start_matches("0x"), 16).ok()?, u64::from_str_radix(b.trim_start_matches("0x"), 16).ok()?))
            }),
            mapped_bytes: 0,
            peak_mapped: 0,
            ext: None,
            log: Vec::new(),
            call_depth: 0,
            slice: 20_000,
            hle_cur: 0,
            thermal: true,
            min_freq_factor: 1.0,
        };
        // the return-to-host trampoline lives at the start of the HLE code area
        let t = m.alloc_hle_code(&[0xD400_0001 | ((RETURN_SVC as u32) << 5)]);
        debug_assert_eq!(t, HLE_CODE);
        m
    }

    pub fn return_trampoline(&self) -> u64 {
        HLE_CODE
    }

    pub fn alloc_hle_code(&mut self, words: &[u32]) -> u64 {
        let a = self.hle_code_next;
        for (k, w) in words.iter().enumerate() {
            self.mem.w32(a + 4 * k as u64, *w).expect("hle code area");
        }
        self.hle_code_next += 4 * words.len() as u64;
        a
    }

    pub fn alloc_hle_data(&mut self, size: u64, align: u64) -> u64 {
        let a = (self.hle_data_next + align - 1) & !(align - 1);
        self.hle_data_next = a + size;
        assert!(self.hle_data_next < HLE_DATA + HLE_DATA_SIZE, "HLE data area full");
        a
    }

    /// Registers a host function and returns the guest address of a stub that calls it.
    pub fn register_hle(&mut self, name: &str, f: HleFn) -> u64 {
        let idx = self.hle_table.len() as u32 + 1;
        assert!(idx < RETURN_SVC as u32);
        self.hle_table.push((name.to_string(), f));
        // svc #idx ; ret
        self.alloc_hle_code(&[0xD400_0001 | (idx << 5), 0xD65F_03C0])
    }

    pub fn now_ns(&self) -> f64 {
        match self.clock {
            ClockMode::Virtual => self.threads.get(self.cur).map(|t| t.vtime).unwrap_or(0.0),
            ClockMode::Host => self.host_start.elapsed().as_nanos() as f64,
        }
    }

    pub fn device_time_ns(&self) -> f64 {
        self.threads.iter().map(|t| t.vtime).fold(0.0, f64::max)
    }

    // ------------------------------------------------------------- memory map

    pub fn mmap_alloc(&mut self, len: u64, align: u64) -> Option<u64> {
        let len = (len + 0xfff) & !0xfff;
        let align = align.max(0x1000);
        for k in 0..self.free_ranges.len() {
            let (s, l) = self.free_ranges[k];
            let a = (s + align - 1) & !(align - 1);
            if a + len <= s + l {
                // split
                let mut repl = Vec::new();
                if a > s {
                    repl.push((s, a - s));
                }
                if a + len < s + l {
                    repl.push((a + len, s + l - (a + len)));
                }
                self.free_ranges.splice(k..k + 1, repl);
                self.mapped_bytes += len;
                self.peak_mapped = self.peak_mapped.max(self.mapped_bytes);
                return Some(a);
            }
        }
        None
    }

    pub fn mmap_free(&mut self, a: u64, len: u64) {
        let len = (len + 0xfff) & !0xfff;
        if a < MMAP_BASE || a + len > MMAP_END {
            return;
        }
        self.mem.discard(a, len);
        self.mapped_bytes = self.mapped_bytes.saturating_sub(len);
        self.free_ranges.push((a, len));
        self.free_ranges.sort();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (s, l) in self.free_ranges.drain(..) {
            if let Some(last) = merged.last_mut() {
                if last.0 + last.1 >= s {
                    let end = (last.0 + last.1).max(s + l);
                    last.1 = end - last.0;
                    continue;
                }
            }
            merged.push((s, l));
        }
        self.free_ranges = merged;
    }

    fn mmap_reserve_fixed(&mut self, a: u64, len: u64) {
        let len = (len + 0xfff) & !0xfff;
        let mut out = Vec::new();
        for &(s, l) in &self.free_ranges {
            let e = s + l;
            if a + len <= s || a >= e {
                out.push((s, l));
                continue;
            }
            if a > s {
                out.push((s, a - s));
            }
            if a + len < e {
                out.push((a + len, e - (a + len)));
            }
        }
        self.free_ranges = out;
    }

    // ------------------------------------------------------------- threads

    pub fn spawn_thread(&mut self, cpu: Cpu, vtime: f64) -> u32 {
        let tid = self.next_tid;
        self.next_tid += 1;
        // place the thread on the fastest cluster with a free core
        let mut core = self.profile.clusters.len() - 1;
        for (ci, c) in self.profile.clusters.iter().enumerate() {
            let used = self.threads.iter().filter(|t| t.state != ThreadState::Exited && t.core == ci).count();
            if used < c.count as usize {
                core = ci;
                break;
            }
        }
        let accounted = cpu.counts;
        self.threads.push(Thread {
            tid,
            cpu,
            state: ThreadState::Runnable,
            vtime,
            core,
            busy_ns: 0.0,
            clear_tid: 0,
            accounted,
            name: format!("thread-{tid}"),
            retval: 0,
            detached: false,
            poll_deadline: None,
        });
        tid
    }

    pub fn cur_thread(&mut self) -> &mut Thread {
        &mut self.threads[self.cur]
    }
    pub fn cpu(&mut self) -> &mut Cpu {
        &mut self.threads[self.cur].cpu
    }
    pub fn arg(&self, n: usize) -> u64 {
        self.threads[self.cur].cpu.x[n]
    }
    pub fn set_ret(&mut self, v: u64) {
        self.threads[self.cur].cpu.x[0] = v;
    }

    /// Converts the instructions retired since the last call into virtual time.
    pub fn account(&mut self, idx: usize) {
        let t = &mut self.threads[idx];
        let mut delta = [0u64; class::COUNT];
        for c in 0..class::COUNT {
            delta[c] = t.cpu.counts[c] - t.accounted[c];
        }
        t.accounted = t.cpu.counts;
        let core = t.core;
        let f = if self.thermal {
            // heat follows the work done on the fast clusters
            let busy = self
                .threads
                .iter()
                .filter(|t| t.core + 1 < self.profile.clusters.len() || self.profile.clusters.len() == 1)
                .map(|t| t.busy_ns)
                .fold(0.0, f64::max);
            self.profile.thermal_factor(core, busy / 1e9)
        } else {
            1.0
        };
        self.min_freq_factor = self.min_freq_factor.min(f);
        let ns = self.profile.ns_for(&delta, core, f);
        self.threads[idx].vtime += ns;
        self.threads[idx].busy_ns += ns;
    }

    /// Picks the next thread to run: the runnable or waking thread with the
    /// smallest virtual time (discrete-event scheduling: each thread is
    /// treated as running on its own core).
    fn schedule(&mut self) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for (k, t) in self.threads.iter().enumerate() {
            let at = match t.state {
                ThreadState::Runnable => t.vtime,
                ThreadState::Sleep { until } => until.max(t.vtime),
                ThreadState::Futex { deadline: Some(d), .. } => d.max(t.vtime),
                ThreadState::Poll { deadline: Some(d) } => d.max(t.vtime),
                _ => continue,
            };
            if best.map_or(true, |(_, b)| at < b) {
                best = Some((k, at));
            }
        }
        let (k, at) = best?;
        let t = &mut self.threads[k];
        match t.state {
            ThreadState::Sleep { .. } => {
                t.vtime = at;
                t.state = ThreadState::Runnable;
            }
            ThreadState::Futex { .. } => {
                t.vtime = at;
                t.state = ThreadState::Runnable;
                t.cpu.x[0] = errno(ETIMEDOUT);
            }
            ThreadState::Poll { .. } => {
                t.vtime = at;
                t.state = ThreadState::Runnable;
            }
            _ => {}
        }
        Some(k)
    }

    pub fn futex_wake(&mut self, addr: u64, n: u64) -> u64 {
        let waker_time = self.threads.get(self.cur).map(|t| t.vtime).unwrap_or(0.0);
        let mut woken = 0;
        for t in self.threads.iter_mut() {
            if woken >= n {
                break;
            }
            if let ThreadState::Futex { addr: a, .. } = t.state {
                if a == addr {
                    t.state = ThreadState::Runnable;
                    t.cpu.x[0] = 0;
                    t.vtime = t.vtime.max(waker_time);
                    woken += 1;
                }
            }
        }
        woken
    }

    fn switch_to(&mut self, k: usize) {
        if self.last_ran != k {
            self.threads[k].cpu.excl = None;
            self.last_ran = k;
        }
    }

    pub fn exit_thread(&mut self, idx: usize, code: u64) {
        let ct = self.threads[idx].clear_tid;
        self.threads[idx].state = ThreadState::Exited;
        self.threads[idx].retval = code;
        if ct != 0 {
            let _ = self.mem.w32(ct, 0);
            let saved = self.cur;
            self.cur = idx;
            self.futex_wake(ct, u64::MAX);
            self.cur = saved;
        }
        let tid = self.threads[idx].tid;
        let t_end = self.threads[idx].vtime;
        for t in self.threads.iter_mut() {
            if t.state == (ThreadState::Join { tid }) {
                t.state = ThreadState::Runnable;
                t.vtime = t.vtime.max(t_end);
                t.cpu.x[0] = 0;
            }
        }
    }

    // ------------------------------------------------------------- execution

    /// Runs the guest until it exits, crashes, deadlocks, or `max_insns` is reached.
    pub fn run(&mut self, max_insns: u64) -> Stop {
        let limit = self.total_insns.saturating_add(max_insns);
        loop {
            if let Some(c) = self.exit_code {
                return Stop::Exited(c);
            }
            if self.stop_request {
                self.stop_request = false;
                return Stop::Paused;
            }
            if self.total_insns >= limit {
                return Stop::Budget;
            }
            let k = match self.schedule() {
                Some(k) => k,
                None => {
                    if self.threads.iter().all(|t| t.state == ThreadState::Exited) {
                        return Stop::Exited(self.exit_code.unwrap_or(0));
                    }
                    return Stop::Deadlock;
                }
            };
            self.cur = k;
            self.switch_to(k);
            let slice = self.slice.min(limit - self.total_insns).max(1);
            let (exit, n) = {
                let t = &mut self.threads[k];
                t.cpu.run(&mut self.mem, slice)
            };
            self.total_insns += n;
            self.account(k);
            match exit {
                Exit::Budget => {}
                Exit::Svc(0) => self.syscall(),
                Exit::Svc(RETURN_SVC) => {
                    return Stop::Crash("guest returned to host trampoline outside a host call".into());
                }
                Exit::Svc(idx) => {
                    if let Err(e) = self.call_hle(idx) {
                        return Stop::Crash(e);
                    }
                }
                other => return Stop::Crash(self.describe_exit(other)),
            }
        }
    }

    fn call_hle(&mut self, idx: u16) -> Result<(), String> {
        if idx == crate::hle::HOSTCALL {
            return crate::hle::host_call(self);
        }
        self.hle_cur = idx;
        let (name, f) = self
            .hle_table
            .get(idx as usize - 1)
            .cloned()
            .ok_or_else(|| format!("unknown HLE call {idx}"))?;
        f(self).map_err(|e| format!("{name}: {e}"))
    }

    /// Calls a guest function from the host on the current thread and runs it
    /// to completion (no thread switches happen during the call).
    pub fn call_guest(&mut self, func: u64, args: &[u64]) -> Result<u64, String> {
        let k = self.cur;
        let saved = self.threads[k].cpu.clone();
        {
            let cpu = &mut self.threads[k].cpu;
            for (n, a) in args.iter().enumerate().take(8) {
                cpu.x[n] = *a;
            }
            cpu.x[30] = HLE_CODE;
            cpu.pc = func;
            // keep the stack 16-byte aligned below the caller's frame
            cpu.x[31] = (cpu.x[31] - 256) & !15;
        }
        self.call_depth += 1;
        let result = loop {
            self.switch_to(k);
            let (exit, n) = {
                let t = &mut self.threads[k];
                t.cpu.run(&mut self.mem, 1 << 20)
            };
            self.total_insns += n;
            self.account(k);
            match exit {
                Exit::Budget => {}
                Exit::Svc(0) => {
                    self.syscall();
                    if self.threads[k].state != ThreadState::Runnable {
                        // a blocking call inside a host->guest call: let others run
                        let saved_cur = self.cur;
                        loop {
                            if self.threads[k].state == ThreadState::Runnable || self.exit_code.is_some() {
                                break;
                            }
                            match self.schedule() {
                                Some(j) if j != k => {
                                    self.cur = j;
                                    self.switch_to(j);
                                    let (e, n) = self.threads[j].cpu.run(&mut self.mem, self.slice);
                                    self.total_insns += n;
                                    self.account(j);
                                    match e {
                                        Exit::Svc(0) => self.syscall(),
                                        Exit::Svc(RETURN_SVC) => {}
                                        Exit::Svc(idx) => {
                                            self.call_hle(idx)?;
                                        }
                                        Exit::Budget => {}
                                        other => return Err(self.describe_exit(other)),
                                    }
                                }
                                Some(_) => {}
                                None => break,
                            }
                        }
                        self.cur = saved_cur;
                    }
                    if self.exit_code.is_some() {
                        break Err("process exited during host call".to_string());
                    }
                }
                Exit::Svc(RETURN_SVC) => break Ok(self.threads[k].cpu.x[0]),
                Exit::Svc(idx) => {
                    if let Err(e) = self.call_hle(idx) {
                        break Err(e);
                    }
                }
                other => break Err(self.describe_exit(other)),
            }
        };
        self.call_depth -= 1;
        let counts = self.threads[k].cpu.counts;
        let ret_q0 = self.threads[k].cpu.q[0];
        self.threads[k].cpu = saved;
        self.threads[k].cpu.counts = counts;
        self.threads[k].cpu.q[0] = ret_q0;
        self.cur = k;
        result
    }

    pub fn describe_exit(&self, e: Exit) -> String {
        let t = &self.threads[self.cur];
        let pc = t.cpu.pc;
        let what = match e {
            Exit::Fault(Fault { addr, write }) => {
                format!("segmentation fault: {} at {:#x}", if write { "write" } else { "read" }, addr)
            }
            Exit::Undefined(i) => format!("unimplemented or undefined instruction {:#010x}", i),
            Exit::Brk(n) => format!("brk #{n} (abort/trap)"),
            _ => format!("{e:?}"),
        };
        let mut s = format!("{what} at pc={:#x} (thread {})", pc, t.tid);
        if let Some(sym) = crate::hle::symbolize(self, pc) {
            s.push_str(&format!(" in {sym}"));
        }
        let lr = t.cpu.x[30];
        if let Some(sym) = crate::hle::symbolize(self, lr) {
            s.push_str(&format!("; lr={:#x} in {sym}", lr));
        }
        s
    }

    // ------------------------------------------------------------- program loading

    /// Loads a static (or static-pie) AArch64 Linux executable and prepares the main thread.
    pub fn load_static(&mut self, data: Vec<u8>, argv: &[String], envp: &[String]) -> Result<(), String> {
        let elf = Elf::parse(data)?;
        let (lo, hi) = elf.span();
        let bias = if elf.ty == crate::elf::ET_DYN { PIE_BASE - lo } else { 0 };
        if elf.phdrs.iter().any(|p| p.ty == 3) {
            return Err("dynamically linked executable: use an APK or a static binary".into());
        }
        elf.load(&mut self.mem, bias)?;
        self.brk_start = bias + hi + 0x10000;
        self.brk = self.brk_start;
        let phdr = bias + lo + elf.phoff; // works when the first segment maps the ELF header
        let entry = bias + elf.entry;
        let mut cpu = Cpu::default();
        let sp = self.setup_stack(argv, envp, &[(3, phdr), (4, 56), (5, elf.phnum as u64), (9, entry), (7, 0)])?;
        cpu.x[31] = sp;
        cpu.pc = entry;
        self.spawn_thread(cpu, 0.0);
        Ok(())
    }

    pub fn setup_stack(&mut self, argv: &[String], envp: &[String], extra_aux: &[(u64, u64)]) -> Result<u64, String> {
        let stack_lo = STACK_TOP - STACK_SIZE;
        self.mmap_reserve_fixed(stack_lo, STACK_SIZE);
        let mut p = STACK_TOP - 16;
        let mut put_str = |m: &mut Mem, s: &str| -> u64 {
            p -= s.len() as u64 + 1;
            m.write_bytes(p, s.as_bytes()).unwrap();
            m.w8(p + s.len() as u64, 0).unwrap();
            p
        };
        let argv_p: Vec<u64> = argv.iter().map(|s| put_str(&mut self.mem, s)).collect();
        let envp_p: Vec<u64> = envp.iter().map(|s| put_str(&mut self.mem, s)).collect();
        let platform = put_str(&mut self.mem, "aarch64");
        let execfn = argv_p.first().copied().unwrap_or(0);
        p &= !15;
        p -= 16;
        let random = p;
        for k in 0..16 {
            self.mem.w8(random + k, (k as u8).wrapping_mul(37).wrapping_add(11)).unwrap();
        }
        // HWCAP: FP | ASIMD | CRC32 | ATOMICS
        let hwcap = 1 | 2 | (1 << 7) | (1 << 8);
        let mut aux: Vec<(u64, u64)> = vec![
            (6, 4096),
            (16, hwcap),
            (17, 100),
            (11, 0),
            (12, 0),
            (13, 0),
            (14, 0),
            (23, 0),
            (25, random),
            (31, execfn),
            (15, platform),
            (26, 0),
        ];
        aux.extend_from_slice(extra_aux);
        aux.push((0, 0));
        let words = 1 + argv_p.len() + 1 + envp_p.len() + 1 + aux.len() * 2;
        p -= words as u64 * 8;
        p &= !15;
        let mut w = p;
        let mut push = |m: &mut Mem, v: u64| {
            m.w64(w, v).unwrap();
            w += 8;
        };
        push(&mut self.mem, argv_p.len() as u64);
        for a in &argv_p {
            push(&mut self.mem, *a);
        }
        push(&mut self.mem, 0);
        for e in &envp_p {
            push(&mut self.mem, *e);
        }
        push(&mut self.mem, 0);
        for (k, v) in aux {
            push(&mut self.mem, k);
            push(&mut self.mem, v);
        }
        Ok(p)
    }

    // ------------------------------------------------------------- files

    pub fn add_fd(&mut self, fd: Fd) -> i64 {
        for (k, slot) in self.fds.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(fd);
                return k as i64;
            }
        }
        self.fds.push(Some(fd));
        (self.fds.len() - 1) as i64
    }

    pub fn emit_stdout(&mut self, data: &[u8], err: bool) {
        self.stdout.extend_from_slice(data);
        if self.echo_stdout {
            if err {
                let _ = std::io::stderr().write_all(data);
            } else {
                let _ = std::io::stdout().write_all(data);
                let _ = std::io::stdout().flush();
            }
        }
    }

    fn synthetic_file(&self, path: &str) -> Option<Vec<u8>> {
        let p = &self.profile;
        let ncpu = p.cores();
        let little = p.clusters.last().map(|c| c.count).unwrap_or(0);
        match path {
            "/proc/cpuinfo" => {
                let mut s = String::new();
                for k in 0..ncpu {
                    let part = if k >= little { "0xd0b" } else { "0xd05" };
                    s.push_str(&format!(
                        "processor\t: {k}\nBogoMIPS\t: 26.00\nFeatures\t: fp asimd evtstrm crc32 atomics cpuid\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x1\nCPU part\t: {part}\nCPU revision\t: 0\n\n"
                    ));
                }
                s.push_str(&format!("Hardware\t: {}\n", p.soc));
                Some(s.into_bytes())
            }
            "/sys/devices/system/cpu/possible" | "/sys/devices/system/cpu/online" | "/sys/devices/system/cpu/present" => {
                Some(format!("0-{}\n", ncpu - 1).into_bytes())
            }
            "/proc/meminfo" => Some(
                format!(
                    "MemTotal:       {} kB\nMemFree:        {} kB\nMemAvailable:   {} kB\n",
                    p.ram_mb * 1024,
                    p.ram_mb * 512,
                    p.ram_mb * 600
                )
                .into_bytes(),
            ),
            "/proc/self/maps" => Some(Vec::new()),
            "/dev/urandom" | "/dev/random" => Some((0..4096u32).map(|k| (k.wrapping_mul(2654435761) >> 13) as u8).collect()),
            _ => None,
        }
    }

    pub fn open_path(&mut self, path: &str) -> Result<Fd, i64> {
        let r = self.open_path_inner(path);
        if self.trace_files {
            eprintln!("[open] {} -> {}", path, match &r { Ok(Fd::File { data, .. }) => format!("{} bytes", data.len()), Ok(_) => "ok".into(), Err(e) => format!("err {e}") });
        }
        r
    }

    /// Host path for a guest path inside the app's writable storage (the rootfs).
    pub fn rootfs_path(&self, path: &str) -> Option<std::path::PathBuf> {
        let root = self.rootfs.as_ref()?;
        let rel = path.trim_start_matches('/');
        if rel.split('/').any(|c| c == "..") {
            return None;
        }
        Some(root.join(rel))
    }

    fn open_path_inner(&mut self, path: &str) -> Result<Fd, i64> {
        if path == "/dev/null" {
            return Ok(Fd::Null);
        }
        if let Some(d) = self.synthetic_file(path) {
            return Ok(Fd::File { data: std::rc::Rc::new(d), pos: 0, path: path.to_string() });
        }
        if let Some(ext) = crate::hle::open_virtual_file(self, path) {
            return Ok(Fd::File { data: std::rc::Rc::new(ext), pos: 0, path: path.to_string() });
        }
        if let Some(root) = &self.rootfs {
            let rel = path.trim_start_matches('/');
            if rel.contains("..") {
                return Err(ENOENT);
            }
            let hp = root.join(rel);
            if let Ok(d) = std::fs::read(&hp) {
                return Ok(Fd::File { data: std::rc::Rc::new(d), pos: 0, path: path.to_string() });
            }
        }
        Err(ENOENT)
    }

    // ------------------------------------------------------------- syscalls

    fn syscall(&mut self) {
        let nr = self.arg(8);
        let a = [self.arg(0), self.arg(1), self.arg(2), self.arg(3), self.arg(4), self.arg(5)];
        let r = self.do_syscall(nr, a);
        if self.trace_syscalls {
            eprintln!("[syscall] t={:.4} tid={} nr={} args={:x?} -> {:#x}", self.now_ns() / 1e9, self.threads[self.cur].tid, nr, &a[..4], r);
        }
        // a blocking call may have set state; return value already set in that case
        if matches!(self.threads[self.cur].state, ThreadState::Poll { .. }) {
            return;
        }
        if self.threads[self.cur].state == ThreadState::Runnable || nr != 98 {
            self.threads[self.cur].cpu.x[0] = r;
        }
    }

    fn do_syscall(&mut self, nr: u64, a: [u64; 6]) -> u64 {
        match nr {
            63 => self.sys_read(a[0], a[1], a[2]),
            64 => self.sys_write(a[0], a[1], a[2]),
            65 | 66 => {
                // readv / writev
                let mut total = 0u64;
                for k in 0..a[2] {
                    let base = self.mem.r64(a[1] + 16 * k).unwrap_or(0);
                    let len = self.mem.r64(a[1] + 16 * k + 8).unwrap_or(0);
                    let r = if nr == 66 { self.sys_write(a[0], base, len) } else { self.sys_read(a[0], base, len) };
                    if (r as i64) < 0 {
                        return if total > 0 { total } else { r };
                    }
                    total += r;
                    if r < len {
                        break;
                    }
                }
                total
            }
            56 => {
                let path = self.mem.cstr_lossy(a[1]);
                let flags = a[2];
                if flags & 0o3 != 0 || flags & 0o100 != 0 {
                    // write access: only inside the app's writable storage
                    let Some(hp) = self.rootfs_path(&path) else { return errno(ENOENT) };
                    if flags & 0o100 != 0 {
                        if let Some(d) = hp.parent() {
                            let _ = std::fs::create_dir_all(d);
                        }
                    }
                    let mut o = std::fs::OpenOptions::new();
                    o.read(flags & 0o3 != 1).write(flags & 0o3 != 0 || flags & 0o100 != 0);
                    if flags & 0o100 != 0 {
                        if flags & 0o200 != 0 { o.create_new(true); } else { o.create(true); }
                    }
                    if flags & 0o1000 != 0 { o.truncate(true); }
                    if flags & 0o2000 != 0 { o.append(true); }
                    return match o.open(&hp) {
                        Ok(f) => self.add_fd(Fd::Writable { file: f }) as u64,
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => errno(EEXIST),
                        Err(_) => errno(ENOENT),
                    };
                }
                if flags & 0o200000 != 0 {
                    // O_DIRECTORY: only for existence checks; listing goes through the Java layer
                    return match self.rootfs_path(&path) {
                        Some(hp) if hp.is_dir() => self.add_fd(Fd::Null) as u64,
                        _ => errno(ENOENT),
                    };
                }
                match self.open_path(&path) {
                    Ok(fd) => self.add_fd(fd) as u64,
                    Err(e) => errno(e),
                }
            }
            57 => {
                let fd = a[0] as usize;
                if fd < self.fds.len() && self.fds[fd].is_some() {
                    self.fds[fd] = None;
                    0
                } else {
                    errno(EBADF)
                }
            }
            62 => {
                let fd = a[0] as usize;
                match self.fds.get_mut(fd).and_then(|f| f.as_mut()) {
                    Some(Fd::File { data, pos, .. }) => {
                        let np = match a[2] {
                            0 => a[1] as i64,
                            1 => *pos as i64 + a[1] as i64,
                            2 => data.len() as i64 + a[1] as i64,
                            _ => return errno(EINVAL),
                        };
                        if np < 0 {
                            return errno(EINVAL);
                        }
                        *pos = np as usize;
                        np as u64
                    }
                    Some(Fd::Writable { file }) => {
                        use std::io::{Seek, SeekFrom};
                        let w = match a[2] {
                            0 => SeekFrom::Start(a[1]),
                            1 => SeekFrom::Current(a[1] as i64),
                            2 => SeekFrom::End(a[1] as i64),
                            _ => return errno(EINVAL),
                        };
                        match file.seek(w) {
                            Ok(p) => p,
                            Err(_) => errno(EINVAL),
                        }
                    }
                    Some(_) => errno(ESPIPE),
                    None => errno(EBADF),
                }
            }
            67 => {
                // pread64
                let fd = a[0] as usize;
                if let Some(Some(Fd::File { data, .. })) = self.fds.get(fd) {
                    let data = data.clone();
                    let off = a[3] as usize;
                    let n = (a[2] as usize).min(data.len().saturating_sub(off));
                    if self.mem.write_bytes(a[1], &data[off..off + n]).is_err() {
                        return errno(14);
                    }
                    n as u64
                } else {
                    errno(EBADF)
                }
            }
            79 | 80 => {
                // newfstatat / fstat: fill a minimal struct stat
                let (size, mode) = if nr == 80 {
                    match self.fds.get(a[0] as usize).and_then(|f| f.as_ref()) {
                        Some(Fd::File { data, .. }) => (data.len() as u64, 0o100644),
                        Some(Fd::Writable { file }) => (file.metadata().map(|m| m.len()).unwrap_or(0), 0o100644),
                        Some(_) => (0, 0o020666),
                        None => return errno(EBADF),
                    }
                } else {
                    let path = self.mem.cstr_lossy(a[1]);
                    if path.is_empty() && a[3] & 0x1000 != 0 {
                        match self.fds.get(a[0] as usize).and_then(|f| f.as_ref()) {
                            Some(Fd::File { data, .. }) => (data.len() as u64, 0o100644),
                            Some(_) => (0, 0o020666),
                            None => return errno(EBADF),
                        }
                    } else if let Some(md) = self.rootfs_path(&path).and_then(|hp| std::fs::metadata(hp).ok()) {
                        if md.is_dir() { (4096, 0o040755) } else { (md.len(), 0o100644) }
                    } else {
                        match self.open_path(&path) {
                            Ok(Fd::File { data, .. }) => (data.len() as u64, 0o100644),
                            Ok(_) => (0, 0o020666),
                            Err(e) => return errno(e),
                        }
                    }
                };
                let st = if nr == 80 { a[1] } else { a[2] };
                let _ = self.mem.fill(st, 0, 128);
                let _ = self.mem.w32(st + 16, mode);
                let _ = self.mem.w32(st + 20, 1);
                let _ = self.mem.w64(st + 48, size);
                let _ = self.mem.w32(st + 56, 4096);
                let _ = self.mem.w64(st + 64, size.div_ceil(512));
                0
            }
            291 => errno(ENOSYS), // statx: libc falls back to fstatat
            48 => {
                let path = self.mem.cstr_lossy(a[1]);
                if self.rootfs_path(&path).map(|hp| hp.exists()).unwrap_or(false) || self.open_path(&path).is_ok() {
                    0
                } else {
                    errno(ENOENT)
                }
            }
            17 => {
                let _ = self.mem.write_bytes(a[0], b"/\0");
                a[0]
            }
            34 => {
                // mkdirat
                let path = self.mem.cstr_lossy(a[1]);
                match self.rootfs_path(&path) {
                    Some(hp) if hp.exists() => errno(EEXIST),
                    Some(hp) => match std::fs::create_dir(&hp) {
                        Ok(_) => 0,
                        Err(_) => errno(ENOENT),
                    },
                    None => errno(EACCES),
                }
            }
            35 => {
                // unlinkat (AT_REMOVEDIR = 0x200)
                let path = self.mem.cstr_lossy(a[1]);
                match self.rootfs_path(&path) {
                    Some(hp) => {
                        let r = if a[2] & 0x200 != 0 { std::fs::remove_dir(&hp) } else { std::fs::remove_file(&hp) };
                        if r.is_ok() { 0 } else { errno(ENOENT) }
                    }
                    None => errno(EACCES),
                }
            }
            38 | 276 => {
                // renameat / renameat2
                let (from, to) = (self.mem.cstr_lossy(a[1]), self.mem.cstr_lossy(a[3]));
                match (self.rootfs_path(&from), self.rootfs_path(&to)) {
                    (Some(f), Some(t)) => if std::fs::rename(f, t).is_ok() { 0 } else { errno(ENOENT) },
                    _ => errno(EACCES),
                }
            }
            46 => match self.fds.get(a[0] as usize).and_then(|f| f.as_ref()) {
                Some(Fd::Writable { file }) => if file.set_len(a[1]).is_ok() { 0 } else { errno(EINVAL) },
                _ => errno(EINVAL),
            },
            82 | 83 => 0, // fsync / fdatasync
            78 => errno(EINVAL), // readlinkat
            29 => errno(ENOTTY), // ioctl
            25 => 0,             // fcntl
            23 | 24 => a[0],     // dup/dup3 (shallow)
            59 => {
                let id = self.pipes.len();
                self.pipes.push(VecDeque::new());
                let r = self.add_fd(Fd::Pipe { id, write: false });
                let w = self.add_fd(Fd::Pipe { id, write: true });
                let _ = self.mem.w32(a[0], r as u32);
                let _ = self.mem.w32(a[0] + 4, w as u32);
                0
            }
            73 => self.sys_ppoll(a),
            93 => {
                let cur = self.cur;
                self.exit_thread(cur, a[0]);
                if self.threads.iter().all(|t| t.state == ThreadState::Exited) {
                    self.exit_code = Some(a[0] as i32);
                }
                0
            }
            94 => {
                self.exit_code = Some(a[0] as i32);
                0
            }
            96 => {
                self.threads[self.cur].clear_tid = a[0];
                self.threads[self.cur].tid as u64
            }
            98 => self.sys_futex(a),
            99 | 293 | 132 | 134 | 135 | 129 | 131 | 130 | 167 | 233 | 226 | 228 => 0,
            101 | 115 => {
                // nanosleep / clock_nanosleep
                let req = if nr == 101 { a[0] } else { a[2] };
                let sec = self.mem.r64(req).unwrap_or(0);
                let nsec = self.mem.r64(req + 8).unwrap_or(0);
                let mut d = sec as f64 * 1e9 + nsec as f64;
                if nr == 115 && a[1] & 1 != 0 {
                    d -= self.now_ns();
                }
                let t = &mut self.threads[self.cur];
                t.state = ThreadState::Sleep { until: t.vtime + d.max(0.0) };
                0
            }
            113 => {
                let ns = self.clock_ns(a[0]);
                let _ = self.mem.w64(a[1], (ns / 1e9) as u64);
                let _ = self.mem.w64(a[1] + 8, (ns % 1e9) as u64);
                0
            }
            114 => {
                let _ = self.mem.w64(a[1], 0);
                let _ = self.mem.w64(a[1] + 8, 1);
                0
            }
            169 => {
                let ns = self.clock_ns(0);
                let _ = self.mem.w64(a[0], (ns / 1e9) as u64);
                let _ = self.mem.w64(a[0] + 8, ((ns % 1e9) / 1000.0) as u64);
                0
            }
            124 => {
                // sched_yield: give others a chance by charging a little time
                self.threads[self.cur].vtime += 1000.0;
                0
            }
            123 => {
                let n = self.profile.cores();
                let m: u64 = (1u64 << n) - 1;
                let _ = self.mem.fill(a[2], 0, a[1].min(128));
                let _ = self.mem.w64(a[2], m);
                a[1].min(128)
            }
            122 => 0,
            160 => {
                let fields = ["Linux", "localhost", "4.14.186-ferrodroid", "#1 SMP PREEMPT", "aarch64", ""];
                for (k, f) in fields.iter().enumerate() {
                    let _ = self.mem.fill(a[0] + 65 * k as u64, 0, 65);
                    let _ = self.mem.write_bytes(a[0] + 65 * k as u64, f.as_bytes());
                }
                0
            }
            172 => 4242,
            173 => 1,
            174..=177 => 10123,
            178 => self.threads[self.cur].tid as u64,
            179 => {
                let _ = self.mem.fill(a[0], 0, 112);
                let _ = self.mem.w64(a[0] + 32, self.profile.ram_mb << 20);
                let _ = self.mem.w64(a[0] + 40, self.profile.ram_mb << 19);
                let _ = self.mem.w32(a[0] + 104, 1);
                0
            }
            214 => {
                if a[0] == 0 {
                    return self.brk;
                }
                let limit = if self.brk_start < LIB_BASE { LIB_BASE } else { self.brk_start + (512 << 20) };
                if a[0] >= self.brk_start && a[0] < limit {
                    if a[0] > self.brk {
                        self.mapped_bytes += a[0] - self.brk;
                        self.peak_mapped = self.peak_mapped.max(self.mapped_bytes);
                    }
                    self.brk = a[0];
                }
                self.brk
            }
            215 => {
                self.mmap_free(a[0], a[1]);
                0
            }
            216 => {
                // mremap: allocate new, copy, free old
                let (old, olen, nlen) = (a[0], a[1], a[2]);
                if nlen <= olen {
                    return old;
                }
                match self.mmap_alloc(nlen, 0x1000) {
                    Some(n) => {
                        if let Ok(v) = self.mem.read_bytes(old, olen) {
                            let _ = self.mem.write_bytes(n, &v);
                        }
                        self.mmap_free(old, olen);
                        n
                    }
                    None => errno(ENOMEM),
                }
            }
            220 => self.sys_clone(a),
            222 => self.sys_mmap(a),
            261 => {
                if a[3] != 0 {
                    let _ = self.mem.w64(a[3], 8 << 20);
                    let _ = self.mem.w64(a[3] + 8, u64::MAX);
                }
                0
            }
            278 => {
                let mut x = (self.total_insns ^ 0x9E37_79B9_7F4A_7C15).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                for k in 0..a[1] {
                    x ^= x >> 31;
                    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
                    let _ = self.mem.w8(a[0] + k, (x >> 24) as u8);
                }
                a[1]
            }
            _ => {
                if self.trace_syscalls {
                    eprintln!("[syscall] unimplemented {nr}");
                }
                self.log.push(format!("unimplemented syscall {nr}"));
                errno(ENOSYS)
            }
        }
    }

    pub fn clock_ns(&self, clk: u64) -> f64 {
        match clk {
            0 | 5 | 8 | 11 => self.epoch_ns + self.now_ns(),
            _ => self.now_ns(),
        }
    }

    fn sys_read(&mut self, fd: u64, buf: u64, len: u64) -> u64 {
        match self.fds.get_mut(fd as usize).and_then(|f| f.as_mut()) {
            Some(Fd::File { data, pos, .. }) => {
                let n = (len as usize).min(data.len().saturating_sub(*pos));
                let chunk = data[*pos..*pos + n].to_vec();
                *pos += n;
                if self.mem.write_bytes(buf, &chunk).is_err() {
                    return errno(14);
                }
                n as u64
            }
            Some(Fd::Pipe { id, write: false }) => {
                let id = *id;
                let n = (len as usize).min(self.pipes[id].len());
                let v: Vec<u8> = self.pipes[id].drain(..n).collect();
                let _ = self.mem.write_bytes(buf, &v);
                if n == 0 {
                    errno(EAGAIN)
                } else {
                    n as u64
                }
            }
            Some(Fd::Writable { file }) => {
                use std::io::Read;
                let mut v = vec![0u8; len.min(1 << 24) as usize];
                let n = match file.read(&mut v) {
                    Ok(n) => n,
                    Err(_) => return errno(EBADF),
                };
                if self.mem.write_bytes(buf, &v[..n]).is_err() {
                    return errno(14);
                }
                n as u64
            }
            Some(Fd::Stdin) | Some(Fd::Null) => 0,
            Some(_) => errno(EBADF),
            None => errno(EBADF),
        }
    }

    fn sys_write(&mut self, fd: u64, buf: u64, len: u64) -> u64 {
        let data = match self.mem.read_bytes(buf, len) {
            Ok(d) => d,
            Err(_) => return errno(14),
        };
        match self.fds.get_mut(fd as usize).and_then(|f| f.as_mut()) {
            Some(Fd::Stdout) => {
                self.emit_stdout(&data, false);
                len
            }
            Some(Fd::Stderr) => {
                self.emit_stdout(&data, true);
                len
            }
            Some(Fd::Writable { file }) => {
                let _ = file.write_all(&data);
                len
            }
            Some(Fd::Pipe { id, write: true }) => {
                let id = *id;
                self.pipes[id].extend(data.iter());
                let now = self.threads[self.cur].vtime;
                for t in self.threads.iter_mut() {
                    if matches!(t.state, ThreadState::Poll { .. }) {
                        t.state = ThreadState::Runnable;
                        t.vtime = t.vtime.max(now);
                    }
                }
                len
            }
            Some(Fd::Null) => len,
            _ => errno(EBADF),
        }
    }

    fn sys_ppoll(&mut self, a: [u64; 6]) -> u64 {
        let (fds, nfds, tmo) = (a[0], a[1], a[2]);
        let mut ready = 0u64;
        for k in 0..nfds.min(1024) {
            let p = fds + 8 * k;
            let fd = self.mem.r32(p).unwrap_or(u32::MAX) as i32;
            let ev = self.mem.r16(p + 4).unwrap_or(0);
            let rev: u16 = if fd < 0 {
                0
            } else {
                match self.fds.get(fd as usize).and_then(|f| f.as_ref()) {
                    Some(Fd::Pipe { id, write: false }) => {
                        if self.pipes[*id].is_empty() {
                            0
                        } else {
                            ev & 1
                        }
                    }
                    Some(Fd::Stdin) => 0,
                    Some(_) => ev & 0x5,
                    None => 0x20, // POLLNVAL
                }
            };
            let _ = self.mem.w16(p + 6, rev);
            if rev != 0 {
                ready += 1;
            }
        }
        let k = self.cur;
        if ready > 0 {
            self.threads[k].poll_deadline = None;
            return ready;
        }
        let timeout_ns = if tmo == 0 {
            f64::INFINITY
        } else {
            self.mem.r64(tmo).unwrap_or(0) as f64 * 1e9 + self.mem.r64(tmo + 8).unwrap_or(0) as f64
        };
        if timeout_ns <= 0.0 {
            return 0;
        }
        let now = self.threads[k].vtime;
        let deadline = *self.threads[k].poll_deadline.get_or_insert(now + timeout_ns);
        if now >= deadline {
            self.threads[k].poll_deadline = None;
            return 0;
        }
        let t = &mut self.threads[k];
        t.state = ThreadState::Poll { deadline: if deadline.is_finite() { Some(deadline) } else { None } };
        t.cpu.pc -= 4; // restart the svc when woken
        0
    }

    fn sys_mmap(&mut self, a: [u64; 6]) -> u64 {
        let (addr, len, _prot, flags, fd, off) = (a[0], a[1], a[2], a[3], a[4] as i64 as i32, a[5]);
        if len == 0 {
            return errno(EINVAL);
        }
        let fixed = flags & 0x10 != 0 || flags & 0x100000 != 0;
        let target = if fixed {
            if addr < crate::mem::GUARD || addr + len > MEM_SIZE {
                return errno(ENOMEM);
            }
            self.mmap_reserve_fixed(addr, len);
            self.mem.discard(addr, (len + 0xfff) & !0xfff);
            addr
        } else {
            match self.mmap_alloc(len, 0x1000) {
                Some(x) => x,
                None => return errno(ENOMEM),
            }
        };
        if flags & 0x20 == 0 && fd >= 0 {
            if let Some(Some(Fd::File { data, .. })) = self.fds.get(fd as usize) {
                let data = data.clone();
                let s = (off as usize).min(data.len());
                let e = (s + len as usize).min(data.len());
                let _ = self.mem.write_bytes(target, &data[s..e]);
            }
        }
        target
    }

    fn sys_clone(&mut self, a: [u64; 6]) -> u64 {
        let (flags, newsp, ptid, tls, ctid) = (a[0], a[1], a[2], a[3], a[4]);
        if flags & 0x10000 == 0 {
            // no CLONE_THREAD: fork is not supported
            return errno(EAGAIN);
        }
        let mut cpu = self.threads[self.cur].cpu.clone();
        cpu.x[0] = 0;
        if newsp != 0 {
            cpu.x[31] = newsp;
        }
        if flags & 0x80000 != 0 {
            cpu.tpidr = tls;
        }
        let vt = self.threads[self.cur].vtime;
        let tid = self.spawn_thread(cpu, vt);
        let idx = self.threads.len() - 1;
        if flags & 0x200000 != 0 {
            self.threads[idx].clear_tid = ctid;
        }
        if flags & 0x100000 != 0 {
            let _ = self.mem.w32(ptid, tid);
        }
        if flags & 0x0100_0000 != 0 {
            let _ = self.mem.w32(ctid, tid);
        }
        tid as u64
    }

    fn sys_futex(&mut self, a: [u64; 6]) -> u64 {
        let (addr, op, val, timeout) = (a[0], a[1] & 0x7f, a[2], a[3]);
        if let Some((lo, hi)) = self.trace_futex {
            if (addr >= lo && addr < hi) || (op >= 3 && op <= 5 && a[4] >= lo && a[4] < hi) {
                eprintln!(
                    "[futex] t={:.4} tid={} op={} addr={:#x} val={} cur={} a3={:#x} addr2={:#x} val3={:#x}",
                    self.now_ns() / 1e9,
                    self.threads[self.cur].tid,
                    op,
                    addr,
                    val as i64,
                    self.mem.r32(addr).unwrap_or(0) as i32,
                    a[3],
                    a[4],
                    a[5]
                );
            }
        }
        match op {
            0 | 9 => {
                let cur = self.mem.r32(addr).unwrap_or(0);
                if cur as u64 != val & 0xffff_ffff {
                    return errno(EAGAIN);
                }
                let deadline = if timeout != 0 {
                    let s = self.mem.r64(timeout).unwrap_or(0) as f64;
                    let n = self.mem.r64(timeout + 8).unwrap_or(0) as f64;
                    let d = s * 1e9 + n;
                    Some(if op == 9 { d - self.epoch_ns.min(d) } else { self.now_ns() + d })
                } else {
                    None
                };
                self.threads[self.cur].state = ThreadState::Futex { addr, deadline };
                self.threads[self.cur].cpu.x[0] = 0;
                0
            }
            1 | 10 => self.futex_wake(addr, val),
            3 | 4 => {
                // FUTEX_CMP_REQUEUE only acts while *addr still holds val3
                if op == 4 && self.mem.r32(addr).unwrap_or(0) as u64 != a[5] & 0xffff_ffff {
                    return errno(EAGAIN);
                }
                let n = self.futex_wake(addr, val);
                let addr2 = a[4];
                let mut moved = 0;
                for t in self.threads.iter_mut() {
                    if moved >= a[3] {
                        break;
                    }
                    if let ThreadState::Futex { addr: x, deadline } = t.state {
                        if x == addr {
                            t.state = ThreadState::Futex { addr: addr2, deadline };
                            moved += 1;
                        }
                    }
                }
                n + moved
            }
            5 => {
                // FUTEX_WAKE_OP: update *addr2, wake on addr, and on addr2 if the old value passes the test
                let (addr2, v3) = (a[4], a[5] as u32);
                let (fop, cmp) = ((v3 >> 28) & 0xf, (v3 >> 24) & 0xf);
                let mut oparg = (v3 >> 12) & 0xfff;
                let cmparg = v3 & 0xfff;
                if fop & 8 != 0 {
                    oparg = 1u32.wrapping_shl(oparg);
                }
                let old = match self.mem.r32(addr2) {
                    Ok(v) => v,
                    Err(_) => return errno(EFAULT),
                };
                let new = match fop & 7 {
                    0 => oparg,
                    1 => old.wrapping_add(oparg),
                    2 => old | oparg,
                    3 => old & !oparg,
                    4 => old ^ oparg,
                    _ => return errno(ENOSYS),
                };
                let _ = self.mem.w32(addr2, new);
                let n = self.futex_wake(addr, val);
                let (o, c) = (old as i32, cmparg as i32);
                let hit = match cmp {
                    0 => o == c,
                    1 => o != c,
                    2 => o < c,
                    3 => o <= c,
                    4 => o > c,
                    5 => o >= c,
                    _ => false,
                };
                n + if hit { self.futex_wake(addr2, a[3]) } else { 0 }
            }
            _ => errno(ENOSYS),
        }
    }

    pub fn instructions_by_class(&self) -> [u64; class::COUNT] {
        let mut c = [0u64; class::COUNT];
        for t in &self.threads {
            for k in 0..class::COUNT {
                c[k] += t.cpu.counts[k];
            }
        }
        c
    }
}
