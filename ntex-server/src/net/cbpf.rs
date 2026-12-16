//! Classic BPF `SO_REUSEPORT` steering program builder and Linux attachment.
//!
//! Maps an incoming packet's CPU (`SKF_AD_CPU`) to the reuseport socket slot
//! of the worker placed on that CPU (or its physical core via an unclaimed SMT
//! sibling), using `SKF_AD_RXHASH` to spread traffic across workers sharing a
//! placement or arriving on unmapped CPUs.
#![cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
use std::collections::BTreeMap;

use crate::affinity::Placement;

/// Maximum classic BPF program length accepted by Linux (`BPF_MAXINSNS`).
const BPF_MAXINSNS: usize = 4096;

// Classic BPF opcode constants from `<linux/filter.h>`.
const BPF_LD: u16 = 0x00;
const BPF_ALU: u16 = 0x04;
const BPF_JMP: u16 = 0x05;
const BPF_RET: u16 = 0x06;

const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;

const BPF_ADD: u16 = 0x00;
const BPF_MUL: u16 = 0x20;
const BPF_AND: u16 = 0x50;
const BPF_MOD: u16 = 0x90;

const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_JGE: u16 = 0x30;

const BPF_K: u16 = 0x00;
const BPF_A: u16 = 0x10;

const LD_W_ABS: u16 = BPF_LD | BPF_W | BPF_ABS;
const ALU_ADD_K: u16 = BPF_ALU | BPF_ADD | BPF_K;
const ALU_MUL_K: u16 = BPF_ALU | BPF_MUL | BPF_K;
const ALU_AND_K: u16 = BPF_ALU | BPF_AND | BPF_K;
const ALU_MOD_K: u16 = BPF_ALU | BPF_MOD | BPF_K;
const JMP_JA: u16 = BPF_JMP | BPF_JA;
const JMP_JEQ_K: u16 = BPF_JMP | BPF_JEQ | BPF_K;
const JMP_JGE_K: u16 = BPF_JMP | BPF_JGE | BPF_K;
const RET_K: u16 = BPF_RET | BPF_K;
const RET_A: u16 = BPF_RET | BPF_A;

/// Linux ancillary data offset (`SKF_AD_OFF = -0x1000`).
const SKF_AD_OFF: u32 = (-0x1000_i32).cast_unsigned();
/// `SKF_AD_OFF + SKF_AD_RXHASH` (packet hash via `skb_get_hash`).
const SKF_AD_RXHASH: u32 = SKF_AD_OFF.wrapping_add(32);
/// `SKF_AD_OFF + SKF_AD_CPU` (current CPU via `raw_smp_processor_id`).
const SKF_AD_CPU: u32 = SKF_AD_OFF.wrapping_add(36);

#[cfg(target_os = "linux")]
const _: () = {
    assert!(SKF_AD_OFF == libc::SKF_AD_OFF.cast_unsigned());
    assert!(SKF_AD_RXHASH == (libc::SKF_AD_OFF + libc::SKF_AD_RXHASH).cast_unsigned());
    assert!(SKF_AD_CPU == (libc::SKF_AD_OFF + libc::SKF_AD_CPU).cast_unsigned());
};

/// Single classic BPF instruction matching Linux `struct sock_filter`.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SockFilter {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

impl SockFilter {
    const fn new(code: u16, jt: u8, jf: u8, k: u32) -> Self {
        Self { code, jt, jf, k }
    }
}

/// Slot selection target for a mapped CPU.
///
/// Valid worker slots are `base + m * stride` for `m` in `0..count`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Target {
    base: u32,
    count: u32,
}

/// Inclusive CPU range `[lo, hi]` sharing one [`Target`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Range {
    lo: u32,
    hi: u32,
    target: Target,
}

enum Op {
    Raw(SockFilter),
    /// Jump to `target` label if `A <code_op> val` is true; otherwise fall through.
    JumpTrue {
        code: u16,
        val: u32,
        target: usize,
    },
    /// Jump to `target` label if `A <code_op> val` is false; otherwise fall through.
    JumpFalse {
        code: u16,
        val: u32,
        target: usize,
    },
    Label(usize),
}

struct Assembler {
    ops: Vec<Op>,
    next_label: usize,
}

impl Assembler {
    fn new() -> Self {
        Self {
            ops: Vec::new(),
            next_label: 0,
        }
    }

    fn new_label(&mut self) -> usize {
        let id = self.next_label;
        self.next_label += 1;
        id
    }

    fn raw(&mut self, insn: SockFilter) {
        self.ops.push(Op::Raw(insn));
    }

    fn jump_true(&mut self, code: u16, val: u32, target: usize) {
        self.ops.push(Op::JumpTrue { code, val, target });
    }

    fn jump_false(&mut self, code: u16, val: u32, target: usize) {
        self.ops.push(Op::JumpFalse { code, val, target });
    }

    fn label(&mut self, id: usize) {
        self.ops.push(Op::Label(id));
    }

    /// Resolves forward label jumps, widening any jump exceeding `u8::MAX` into
    /// a 2-instruction `BPF_JA` trampoline, and returns `None` if the result
    /// exceeds `BPF_MAXINSNS`.
    fn finish(self) -> Option<Vec<SockFilter>> {
        let mut is_long = vec![false; self.ops.len()];
        let mut label_pos = vec![0usize; self.next_label];

        loop {
            let mut pc = 0usize;
            for (i, op) in self.ops.iter().enumerate() {
                match *op {
                    Op::Label(id) => label_pos[id] = pc,
                    Op::Raw(_) => pc += 1,
                    Op::JumpTrue { .. } | Op::JumpFalse { .. } => {
                        pc += if is_long[i] { 2 } else { 1 };
                    }
                }
            }
            if pc > BPF_MAXINSNS {
                return None;
            }

            let mut changed = false;
            pc = 0;
            for (i, op) in self.ops.iter().enumerate() {
                match *op {
                    Op::Label(_) => {}
                    Op::Raw(_) => pc += 1,
                    Op::JumpTrue { target, .. } | Op::JumpFalse { target, .. } => {
                        let was_long = is_long[i];
                        let target_pc = label_pos[target];
                        debug_assert!(target_pc > pc, "classic BPF jumps must be strictly forward");
                        let delta = target_pc - (pc + 1);
                        if !was_long && delta > usize::from(u8::MAX) {
                            is_long[i] = true;
                            changed = true;
                        }
                        pc += if was_long { 2 } else { 1 };
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let mut out = Vec::with_capacity(self.ops.len());
        for (i, op) in self.ops.iter().enumerate() {
            let pc = out.len();
            match *op {
                Op::Label(id) => debug_assert_eq!(label_pos[id], pc),
                Op::Raw(insn) => out.push(insn),
                Op::JumpTrue { code, val, target } => {
                    let target_pc = label_pos[target];
                    if is_long[i] {
                        let ja = u32::try_from(target_pc - (pc + 2)).ok()?;
                        out.push(SockFilter::new(code, 0, 1, val));
                        out.push(SockFilter::new(JMP_JA, 0, 0, ja));
                    } else {
                        let jt = u8::try_from(target_pc - (pc + 1)).ok()?;
                        out.push(SockFilter::new(code, jt, 0, val));
                    }
                }
                Op::JumpFalse { code, val, target } => {
                    let target_pc = label_pos[target];
                    if is_long[i] {
                        let ja = u32::try_from(target_pc - (pc + 2)).ok()?;
                        out.push(SockFilter::new(code, 1, 0, val));
                        out.push(SockFilter::new(JMP_JA, 0, 0, ja));
                    } else {
                        let jf = u8::try_from(target_pc - (pc + 1)).ok()?;
                        out.push(SockFilter::new(code, 0, jf, val));
                    }
                }
            }
        }

        (out.len() <= BPF_MAXINSNS).then_some(out)
    }
}

fn alu_mod(n: u32) -> SockFilter {
    debug_assert!(n >= 2);
    if n.is_power_of_two() {
        SockFilter::new(ALU_AND_K, 0, 0, n - 1)
    } else {
        SockFilter::new(ALU_MOD_K, 0, 0, n)
    }
}

fn emit_rxhash_mod(asm: &mut Assembler, n: u32) {
    asm.raw(SockFilter::new(LD_W_ABS, 0, 0, SKF_AD_RXHASH));
    asm.raw(alu_mod(n));
    asm.raw(SockFilter::new(RET_A, 0, 0, 0));
}

fn emit_target(asm: &mut Assembler, target: Target, stride: u32) {
    if target.count == 1 {
        asm.raw(SockFilter::new(RET_K, 0, 0, target.base));
        return;
    }
    asm.raw(SockFilter::new(LD_W_ABS, 0, 0, SKF_AD_RXHASH));
    asm.raw(alu_mod(target.count));
    if stride > 1 {
        asm.raw(SockFilter::new(ALU_MUL_K, 0, 0, stride));
    }
    if target.base > 0 {
        asm.raw(SockFilter::new(ALU_ADD_K, 0, 0, target.base));
    }
    asm.raw(SockFilter::new(RET_A, 0, 0, 0));
}

fn emit_tree(
    asm: &mut Assembler,
    ranges: &[Range],
    bound_lo: u32,
    bound_hi: u32,
    fallback: usize,
    stride: u32,
) {
    if ranges.len() == 1 {
        let r = ranges[0];
        if bound_lo >= r.lo && bound_hi <= r.hi {
            emit_target(asm, r.target, stride);
            return;
        }
        if r.lo == r.hi {
            asm.jump_false(JMP_JEQ_K, r.lo, fallback);
        } else {
            if bound_lo < r.lo {
                asm.jump_false(JMP_JGE_K, r.lo, fallback);
            }
            if bound_hi > r.hi {
                asm.jump_true(JMP_JGE_K, r.hi + 1, fallback);
            }
        }
        emit_target(asm, r.target, stride);
        return;
    }

    let mid = ranges.len() / 2;
    let (left, right) = ranges.split_at(mid);
    let split = right[0].lo;
    let right_label = asm.new_label();
    asm.jump_true(JMP_JGE_K, split, right_label);
    emit_tree(asm, left, bound_lo, split - 1, fallback, stride);
    asm.label(right_label);
    emit_tree(asm, right, split, bound_hi, fallback, stride);
}

/// Builds a classic BPF `SO_REUSEPORT` steering program for `workers` sockets
/// using the worker CPU `plan`.
///
/// Returns `None` when steering is unnecessary (`workers < 2` or fewer than
/// two distinct placements) or when the program exceeds `BPF_MAXINSNS`.
pub(crate) fn build_reuseport_cbpf(workers: usize, plan: &[Placement]) -> Option<Vec<SockFilter>> {
    if workers < 2 || plan.len() < 2 {
        return None;
    }
    let cpus: Vec<Vec<usize>> = plan.iter().map(Placement::cpus).collect();
    build_from_cpus(workers, &cpus)
}

/// Builds a classic BPF steering program from per-placement CPU lists, where
/// `placements[p][0]` is the primary CPU and `placements[p][1..]` are its SMT
/// siblings.
fn build_from_cpus(workers: usize, placements: &[Vec<usize>]) -> Option<Vec<SockFilter>> {
    if workers < 2 || placements.len() < 2 {
        return None;
    }
    let n = u32::try_from(workers).ok()?;
    let stride = u32::try_from(placements.len()).ok()?;
    let active = placements.len().min(workers);

    // Pass 1: primary CPUs of active placements.
    // Pass 2: unclaimed SMT siblings of active placements.
    let mut cpu_map = BTreeMap::<u32, Target>::new();
    for (p, cpus) in placements.iter().take(active).enumerate() {
        let Some(&primary) = cpus.first() else {
            continue;
        };
        let cpu = u32::try_from(primary).ok()?;
        let base = u32::try_from(p).ok()?;
        let count = u32::try_from((workers - 1 - p) / placements.len() + 1).ok()?;
        cpu_map.entry(cpu).or_insert(Target { base, count });
    }
    for (p, cpus) in placements.iter().take(active).enumerate() {
        let base = u32::try_from(p).ok()?;
        let count = u32::try_from((workers - 1 - p) / placements.len() + 1).ok()?;
        for &sib in cpus.iter().skip(1) {
            let cpu = u32::try_from(sib).ok()?;
            cpu_map.entry(cpu).or_insert(Target { base, count });
        }
    }
    if cpu_map.is_empty() {
        return None;
    }

    // Fast path: contiguous CPUs `0..R` where every CPU maps 1-to-1 to `cpu % N`
    // (covers sequential non-SMT `0..N` and standard Linux 2-way HT `0..2N`).
    let fast_len = u32::try_from(cpu_map.len()).ok()?;
    let is_fast = (0u32..)
        .zip(cpu_map.iter())
        .all(|(i, (&cpu, &t))| cpu == i && t.count == 1 && t.base == cpu % n);
    if is_fast {
        let mut asm = Assembler::new();
        let fallback = asm.new_label();
        asm.raw(SockFilter::new(LD_W_ABS, 0, 0, SKF_AD_CPU));
        asm.jump_true(JMP_JGE_K, fast_len, fallback);
        if fast_len > n {
            asm.raw(alu_mod(n));
        }
        asm.raw(SockFilter::new(RET_A, 0, 0, 0));
        asm.label(fallback);
        emit_rxhash_mod(&mut asm, n);
        return asm.finish();
    }

    // Collapse consecutive CPUs with the same target into inclusive ranges.
    let mut ranges = Vec::<Range>::with_capacity(cpu_map.len());
    for (cpu, target) in cpu_map {
        if let Some(last) = ranges.last_mut()
            && last.target == target
            && last.hi.checked_add(1) == Some(cpu)
        {
            last.hi = cpu;
            continue;
        }
        ranges.push(Range {
            lo: cpu,
            hi: cpu,
            target,
        });
    }

    let mut asm = Assembler::new();
    let fallback = asm.new_label();
    asm.raw(SockFilter::new(LD_W_ABS, 0, 0, SKF_AD_CPU));
    let first_lo = ranges[0].lo;
    let last_hi = ranges[ranges.len() - 1].hi;
    if first_lo > 0 {
        asm.jump_false(JMP_JGE_K, first_lo, fallback);
    }
    if last_hi < u32::MAX {
        asm.jump_true(JMP_JGE_K, last_hi + 1, fallback);
    }
    emit_tree(&mut asm, &ranges, first_lo, last_hi, fallback, stride);
    asm.label(fallback);
    emit_rxhash_mod(&mut asm, n);
    asm.finish()
}

/// Attaches a classic BPF steering program to the `SO_REUSEPORT` group of `lst`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn attach(lst: &std::net::TcpListener, prog: &[SockFilter]) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::{io, mem};

    if prog.is_empty() || prog.len() > BPF_MAXINSNS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid reuseport cBPF program length",
        ));
    }
    let mut filters: Vec<libc::sock_filter> = prog
        .iter()
        .map(|f| libc::sock_filter {
            code: f.code,
            jt: f.jt,
            jf: f.jf,
            k: f.k,
        })
        .collect();
    let len = u16::try_from(filters.len()).map_err(io::Error::other)?;
    let fprog = libc::sock_fprog {
        len,
        filter: filters.as_mut_ptr(),
    };
    let optlen =
        libc::socklen_t::try_from(mem::size_of::<libc::sock_fprog>()).map_err(io::Error::other)?;
    // SAFETY: `fprog` points to `filters` which stays live across `setsockopt`.
    let res = unsafe {
        libc::setsockopt(
            lst.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_REUSEPORT_CBPF,
            (&raw const fprog).cast(),
            optlen,
        )
    };
    if res == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Detaches any BPF steering program from the `SO_REUSEPORT` group of `lst`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn detach(lst: &std::net::TcpListener) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::{io, mem};

    let dummy: libc::c_int = 0;
    let optlen =
        libc::socklen_t::try_from(mem::size_of::<libc::c_int>()).map_err(io::Error::other)?;
    // SAFETY: `dummy` holds `optlen` bytes.
    let res = unsafe {
        libc::setsockopt(
            lst.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_DETACH_REUSEPORT_BPF,
            (&raw const dummy).cast(),
            optlen,
        )
    };
    if res == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Executes a classic BPF program emitted by [`build_from_cpus`], panicking
    /// on any invalid instruction, out-of-bounds jump, or non-terminating path.
    fn eval_cbpf(prog: &[SockFilter], cpu: u32, rxhash: u32) -> u32 {
        assert!(!prog.is_empty() && prog.len() <= BPF_MAXINSNS);
        let mut pc = 0usize;
        let mut a = 0u32;
        for _ in 0..=prog.len() {
            let insn = prog[pc];
            match insn.code {
                LD_W_ABS => {
                    a = match insn.k {
                        SKF_AD_CPU => cpu,
                        SKF_AD_RXHASH => rxhash,
                        other => panic!("unexpected LD_W_ABS offset {other:#x}"),
                    };
                    pc += 1;
                }
                ALU_ADD_K => {
                    a = a.wrapping_add(insn.k);
                    pc += 1;
                }
                ALU_MUL_K => {
                    a = a.wrapping_mul(insn.k);
                    pc += 1;
                }
                ALU_AND_K => {
                    a &= insn.k;
                    pc += 1;
                }
                ALU_MOD_K => {
                    assert_ne!(insn.k, 0, "division by zero in BPF_MOD");
                    a %= insn.k;
                    pc += 1;
                }
                JMP_JA => {
                    pc = pc + 1 + insn.k as usize;
                }
                JMP_JEQ_K => {
                    let off = if a == insn.k { insn.jt } else { insn.jf };
                    pc = pc + 1 + usize::from(off);
                }
                JMP_JGE_K => {
                    let off = if a >= insn.k { insn.jt } else { insn.jf };
                    pc = pc + 1 + usize::from(off);
                }
                RET_K => return insn.k,
                RET_A => return a,
                other => panic!("unexpected BPF opcode {other:#x}"),
            }
            assert!(
                pc < prog.len(),
                "BPF pc {pc} out of bounds ({})",
                prog.len()
            );
        }
        panic!("BPF program did not terminate");
    }

    /// STATEMENT: Fast-path cBPF generation emits a compact branchless lookup
    /// for contiguous non-SMT CPUs `0..N`, falling back to `SKF_AD_RXHASH % N`
    /// for unmapped CPUs.
    ///
    /// HOW:
    /// - Build a program for 4 workers on CPUs 0..4 and assert it fits in 6
    ///   instructions.
    /// - Evaluate CPUs 0..4 across varying hashes and verify each maps to its
    ///   exact worker slot.
    /// - Evaluate unmapped CPUs 4, 15, and `u32::MAX` and verify `rxhash % 4`.
    #[test]
    fn fast_path_contiguous_no_smt() {
        let plan = vec![vec![0], vec![1], vec![2], vec![3]];
        let prog = build_from_cpus(4, &plan).unwrap();
        assert_eq!(prog.len(), 6);

        for cpu in 0..4u32 {
            for hash in [0, 1, 7, 999, u32::MAX] {
                assert_eq!(eval_cbpf(&prog, cpu, hash), cpu);
            }
        }
        for cpu in [4u32, 15, u32::MAX] {
            for hash in [0, 1, 2, 3, 17, u32::MAX] {
                assert_eq!(eval_cbpf(&prog, cpu, hash), hash % 4);
            }
        }
    }

    /// STATEMENT: Fast-path cBPF generation maps both primary CPUs and
    /// standard Linux 2-way SMT siblings `i + N` to slot `i` in 7 instructions.
    ///
    /// HOW:
    /// - Build a program for 4 workers on an 8-thread HT layout (`0+4`, `1+5`,
    ///   `2+6`, `3+7`) and assert it takes 7 instructions.
    /// - Verify CPUs 0..8 each evaluate to `cpu % 4` regardless of `rxhash`,
    ///   and CPUs `>= 8` evaluate to `rxhash % 4`.
    #[test]
    fn fast_path_standard_smt() {
        let plan = vec![
            vec![0, 4],
            vec![1, 5],
            vec![2, 6],
            vec![3, 7],
            vec![4, 0],
            vec![5, 1],
            vec![6, 2],
            vec![7, 3],
        ];
        let prog = build_from_cpus(4, &plan).unwrap();
        assert_eq!(prog.len(), 7);

        for cpu in 0..8u32 {
            assert_eq!(eval_cbpf(&prog, cpu, 12345), cpu % 4);
        }
        for cpu in [8u32, 63, u32::MAX] {
            for hash in 0..8u32 {
                assert_eq!(eval_cbpf(&prog, cpu, hash), hash % 4);
            }
        }
    }

    /// STATEMENT: General cBPF generation handles paired-sibling SMT, NUMA
    /// interleaving, and non-power-of-two worker counts, collapsing adjacent
    /// sibling CPUs into ranges and falling back to `SKF_AD_RXHASH % N` on
    /// unmapped CPUs.
    ///
    /// HOW:
    /// - Build a program for 3 workers with interleaved paired-sibling cores
    ///   `[0, 1]`, `[4, 5]`, `[2, 3]` (plus an inactive placement `[6, 7]`).
    /// - Evaluate CPUs 0..10 and `u32::MAX` across hashes 0..6 and assert
    ///   mapped CPUs select their core's slot while CPUs 6.. and `u32::MAX`
    ///   return `rxhash % 3`.
    #[test]
    fn general_paired_smt_and_non_pow2_workers() {
        let plan = vec![vec![0, 1], vec![4, 5], vec![2, 3], vec![6, 7]];
        let prog = build_from_cpus(3, &plan).unwrap();

        let expected = [(0, 0), (1, 0), (2, 2), (3, 2), (4, 1), (5, 1)];
        for (cpu, slot) in expected {
            assert_eq!(eval_cbpf(&prog, cpu, 77), slot);
        }
        for cpu in [6u32, 7, 8, 99, u32::MAX] {
            for hash in 0..6u32 {
                assert_eq!(eval_cbpf(&prog, cpu, hash), hash % 3);
            }
        }
    }

    /// STATEMENT: Partial cpusets with gaps below, between, and above active
    /// CPUs route only mapped CPUs directly and send every gap CPU to
    /// `SKF_AD_RXHASH % N`.
    ///
    /// HOW:
    /// - Build a program for 4 workers on CPUs `[2, 3, 6, 7]`.
    /// - Check CPUs 2, 3, 6, 7 map to slots 0, 1, 2, 3 respectively.
    /// - Check gap CPUs 0, 1, 4, 5, 8, and `u32::MAX` return `rxhash % 4`.
    #[test]
    fn partial_cpuset_with_gaps() {
        let plan = vec![vec![2], vec![3], vec![6], vec![7]];
        let prog = build_from_cpus(4, &plan).unwrap();

        for (cpu, slot) in [(2, 0), (3, 1), (6, 2), (7, 3)] {
            assert_eq!(eval_cbpf(&prog, cpu, 999), slot);
        }
        for cpu in [0u32, 1, 4, 5, 8, 128, u32::MAX] {
            for hash in 0..8u32 {
                assert_eq!(eval_cbpf(&prog, cpu, hash), hash % 4);
            }
        }
    }

    /// STATEMENT: When there are more workers than placements, each mapped CPU
    /// and its unclaimed SMT siblings hash across only the slots assigned to
    /// that placement, while unmapped CPUs hash across all workers.
    ///
    /// HOW:
    /// - Build a program for 7 workers across 3 placements (`[0, 3]`, `[1, 4]`,
    ///   `[2, 5]`), assigning slots `{0, 3, 6}`, `{1, 4}`, and `{2, 5}`.
    /// - Evaluate each mapped CPU and sibling across hashes `0..12` and verify
    ///   the exact slot sequence matches `p + (hash % k) * 3`.
    /// - Evaluate unmapped CPU 9 and verify `hash % 7`.
    #[test]
    fn more_workers_than_cpus_shares_via_rxhash() {
        let plan = vec![vec![0, 3], vec![1, 4], vec![2, 5]];
        let prog = build_from_cpus(7, &plan).unwrap();

        for hash in 0..12u32 {
            for cpu in [0, 3] {
                assert_eq!(eval_cbpf(&prog, cpu, hash), (hash % 3) * 3);
            }
            for cpu in [1, 4] {
                assert_eq!(eval_cbpf(&prog, cpu, hash), 1 + (hash % 2) * 3);
            }
            for cpu in [2, 5] {
                assert_eq!(eval_cbpf(&prog, cpu, hash), 2 + (hash % 2) * 3);
            }
            assert_eq!(eval_cbpf(&prog, 9, hash), hash % 7);
        }
    }

    /// STATEMENT: Primary CPU ownership takes precedence over SMT sibling
    /// steering when two active workers share one physical core.
    ///
    /// HOW:
    /// - Build a program for 3 workers on 2 HT cores (`[0, 2]`, `[1, 3]`,
    ///   `[2, 0]`, `[3, 1]`), where worker 0 owns CPU 0, worker 1 owns CPU 1,
    ///   and worker 2 owns CPU 2.
    /// - Verify CPU 2 steers to worker 2 (not worker 0), while unclaimed
    ///   sibling CPU 3 steers to worker 1.
    #[test]
    fn primary_cpu_wins_over_smt_sibling() {
        let plan = vec![vec![0, 2], vec![1, 3], vec![2, 0], vec![3, 1]];
        let prog = build_from_cpus(3, &plan).unwrap();

        assert_eq!(eval_cbpf(&prog, 0, 5), 0);
        assert_eq!(eval_cbpf(&prog, 1, 5), 1);
        assert_eq!(eval_cbpf(&prog, 2, 5), 2);
        assert_eq!(eval_cbpf(&prog, 3, 5), 1);
        assert_eq!(eval_cbpf(&prog, 4, 5), 5 % 3);
    }

    /// STATEMENT: Large interleaved topologies widen forward jumps exceeding
    /// `u8::MAX` via `BPF_JA` trampolines and remain within `BPF_MAXINSNS`.
    ///
    /// HOW:
    /// - Build programs for 256 interleaved CPUs with both 256 workers (`k = 1`)
    ///   and 300 workers (`k >= 1`), asserting both emit `BPF_JA` long jumps
    ///   and stay at or below 4096 instructions.
    /// - Evaluate every CPU `0..270` and `u32::MAX` and confirm exact slot
    ///   selection and in-bounds returns `< workers`.
    #[test]
    fn large_topology_uses_long_jumps() {
        // Interleave even/odd CPUs across 256 cores so the fast path does not match.
        let plan: Vec<Vec<usize>> = (0..256).map(|i| vec![(i * 17) % 256]).collect();

        for workers in [256usize, 300] {
            let prog = build_from_cpus(workers, &plan).unwrap();
            assert!(prog.len() <= BPF_MAXINSNS);
            assert!(
                prog.iter().any(|f| f.code == JMP_JA),
                "expected BPF_JA trampoline for {workers} workers (len={})",
                prog.len()
            );

            for (p, cpus) in plan.iter().enumerate() {
                let cpu = u32::try_from(cpus[0]).unwrap();
                let count = u32::try_from((workers - 1 - p) / plan.len() + 1).unwrap();
                let p_u32 = u32::try_from(p).unwrap();
                let stride = u32::try_from(plan.len()).unwrap();
                for hash in [0u32, 1, 7, 1023] {
                    let got = eval_cbpf(&prog, cpu, hash);
                    let expected = p_u32 + (hash % count) * stride;
                    assert_eq!(got, expected);
                    assert!((got as usize) < workers);
                }
            }
            let workers_u32 = u32::try_from(workers).unwrap();
            for unmapped in [256u32, 512, u32::MAX] {
                for hash in [0u32, 1, 255, 299, 1000] {
                    assert_eq!(eval_cbpf(&prog, unmapped, hash), hash % workers_u32);
                }
            }
        }
    }

    /// STATEMENT: Programs are omitted when steering cannot distinguish
    /// workers (`workers < 2` or fewer than two placements).
    ///
    /// HOW:
    /// - Call `build_from_cpus` with 0 workers, 1 worker, an empty plan, and
    ///   a single-CPU plan and expect `None` in every case.
    #[test]
    fn skips_trivial_configurations() {
        assert!(build_from_cpus(0, &[vec![0], vec![1]]).is_none());
        assert!(build_from_cpus(1, &[vec![0], vec![1]]).is_none());
        assert!(build_from_cpus(4, &[]).is_none());
        assert!(build_from_cpus(4, &[vec![0]]).is_none());
    }

    /// STATEMENT: On Linux, `attach` steers loopback TCP connections to the
    /// exact cBPF-selected reuseport socket without `SO_INCOMING_CPU`, and
    /// `detach` cleanly removes the program.
    ///
    /// HOW:
    /// - Create a 3-socket `SO_REUSEPORT` listener group (non-power-of-two,
    ///   matching `replicate()`) without setting `SO_INCOMING_CPU`.
    /// - Discover up to 3 CPUs usable by this process, build a cBPF program
    ///   with a rotated mapping (`cpu[i] -> slot (i + 1) % 3`), and attach it.
    /// - On a worker thread pinned to each mapped CPU, open 5 connections and
    ///   verify every connection is accepted on the exact rotated slot.
    /// - Detach the cBPF program and verify subsequent connections still
    ///   succeed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn linux_attach_steers_and_detaches() {
        use socket2::{Domain, SockAddr, SockRef, Socket, Type};
        use std::net::{TcpListener, TcpStream};

        let plan = crate::affinity::plan(crate::Affinity::Cpu);
        if plan.len() < 2 {
            return;
        }
        let chosen: Vec<_> = plan.into_iter().take(3).collect();
        let n = 3usize;

        // Replicate ntex's exact listener setup: lst[0] bound without SO_REUSEPORT,
        // then SO_REUSEPORT enabled on lst[0], followed by n-1 clones.
        let l0 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l0.local_addr().unwrap();
        l0.set_nonblocking(true).unwrap();
        SockRef::from(&l0).set_reuse_port(true).unwrap();
        let mut listeners = vec![l0];
        for _ in 1..n {
            let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
            sock.set_reuse_address(true).unwrap();
            sock.set_reuse_port(true).unwrap();
            sock.set_nonblocking(true).unwrap();
            sock.bind(&SockAddr::from(addr)).unwrap();
            sock.listen(128).unwrap();
            listeners.push(sock.into());
        }

        // Rotate slot assignments so even default CPU->slot order would fail if
        // cBPF were not active.
        let mut synthetic: Vec<Vec<usize>> = vec![vec![999_999]; n];
        for (i, p) in chosen.iter().enumerate() {
            let target_slot = (i + 1) % n;
            synthetic[target_slot] = vec![p.cpus()[0]];
        }
        let prog = build_from_cpus(n, &synthetic).unwrap();
        attach(&listeners[0], &prog).unwrap();

        for (i, p) in chosen.iter().enumerate() {
            let expected_slot = (i + 1) % n;
            let p_clone = p.clone();
            let handle = std::thread::spawn(move || {
                assert!(p_clone.apply());
                let mut streams = Vec::new();
                for _ in 0..5 {
                    streams.push(TcpStream::connect(addr).unwrap());
                }
                streams
            });
            let _streams = handle.join().unwrap();

            let mut accepted = [0usize; 3];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while accepted.iter().sum::<usize>() < 5 && std::time::Instant::now() < deadline {
                for (slot, lst) in listeners.iter().enumerate() {
                    if let Ok((_s, _)) = lst.accept() {
                        accepted[slot] += 1;
                    }
                }
                std::thread::yield_now();
            }
            assert_eq!(
                accepted[expected_slot],
                5,
                "CPU {:?} steered to {:?}, expected all 5 on slot {expected_slot}",
                p.cpus()[0],
                accepted
            );
        }

        detach(&listeners[0]).unwrap();
        let _c = TcpStream::connect(addr).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut got = false;
        while !got && std::time::Instant::now() < deadline {
            for lst in &listeners {
                if lst.accept().is_ok() {
                    got = true;
                    break;
                }
            }
            std::thread::yield_now();
        }
        assert!(got, "connection failed after detaching reuseport cBPF");
    }

    /// STATEMENT: Linux's kernel classic-BPF verifier accepts a large
    /// interleaved steering program containing `BPF_JA` long-jump trampolines.
    ///
    /// HOW:
    /// - Create a 2-socket `SO_REUSEPORT` group and build a 256-CPU interleaved
    ///   program whose jump distances require `BPF_JA` trampolines (for 256
    ///   workers, then capped to a 2-worker mapping over 256 CPUs).
    /// - Attach the program via `SO_ATTACH_REUSEPORT_CBPF` and assert `Ok(())`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn linux_kernel_accepts_large_long_jump_program() {
        use socket2::{Domain, SockAddr, SockRef, Socket, Type};
        use std::net::TcpListener;

        let l0 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l0.local_addr().unwrap();
        SockRef::from(&l0).set_reuse_port(true).unwrap();
        let sock = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        sock.set_reuse_address(true).unwrap();
        sock.set_reuse_port(true).unwrap();
        sock.bind(&SockAddr::from(addr)).unwrap();
        sock.listen(128).unwrap();
        let _l1: TcpListener = sock.into();

        // 256 distinct CPUs interleaved across 256 workers -> requires BPF_JA.
        let plan: Vec<Vec<usize>> = (0..256).map(|i| vec![(i * 17) % 256]).collect();
        let prog = build_from_cpus(256, &plan).unwrap();
        assert!(prog.iter().any(|f| f.code == JMP_JA));
        attach(&l0, &prog).unwrap();
        detach(&l0).unwrap();
    }
}
