//! Classic BPF, for the programs that `SO_ATTACH_REUSEPORT_CBPF` attaches to
//! a `SO_REUSEPORT` group: checked when attached, as Linux checks them, and
//! run on a packet to pick the group's socket.
//!
//! The machine has an accumulator `A`, an index register `X` and 16 scratch
//! words. Loads read the packet in network byte order. A load past the end
//! of the packet, or a division by zero, ends the program with 0, as in
//! Linux. Linux's ancillary loads (negative offsets such as `SKF_AD_OFF`)
//! are not modelled: a program that uses one fails to attach.

// The instruction fields, from linux/filter.h. The class is the low 3 bits.
const LD: u16 = 0x00;
const LDX: u16 = 0x01;
const ST: u16 = 0x02;
const STX: u16 = 0x03;
const ALU: u16 = 0x04;
const JMP: u16 = 0x05;
const RET: u16 = 0x06;
const MISC: u16 = 0x07;

// Load sizes and modes.
const W: u16 = 0x00;
const H: u16 = 0x08;
const B: u16 = 0x10;
const IMM: u16 = 0x00;
const ABS: u16 = 0x20;
const IND: u16 = 0x40;
const MEM: u16 = 0x60;
const LEN: u16 = 0x80;
const MSH: u16 = 0xa0;

// ALU operations and jumps, and their operand: `k` or `X`.
const ADD: u16 = 0x00;
const SUB: u16 = 0x10;
const MUL: u16 = 0x20;
const DIV: u16 = 0x30;
const OR: u16 = 0x40;
const AND: u16 = 0x50;
const LSH: u16 = 0x60;
const RSH: u16 = 0x70;
const NEG: u16 = 0x80;
const MOD: u16 = 0x90;
const XOR: u16 = 0xa0;
const JA: u16 = 0x00;
const JEQ: u16 = 0x10;
const JGT: u16 = 0x20;
const JGE: u16 = 0x30;
const JSET: u16 = 0x40;
const K: u16 = 0x00;
const X: u16 = 0x08;

// Return values, and register moves.
const RET_A: u16 = 0x10;
const TAX: u16 = 0x00;
const TXA: u16 = 0x80;

/// The number of scratch words, and the longest program Linux takes.
const SCRATCH: usize = 16;
const MAX_LEN: usize = 4096;

/// One instruction, as a `struct sock_filter`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Insn {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

/// A checked program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Program(Vec<Insn>);

/// Why a program was refused; `setsockopt` fails with `EINVAL`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invalid;

impl Program {
    /// Checks `insns` as Linux does before it attaches them: 1 to 4096
    /// instructions of known kinds, jumps that land inside the program, no
    /// division by a zero constant, shifts under 32, scratch words that
    /// exist and are stored before they are loaded, and a last instruction
    /// that returns.
    pub(crate) fn new(insns: Vec<Insn>) -> Result<Self, Invalid> {
        let len = insns.len();
        if len == 0 || len > MAX_LEN {
            return Err(Invalid);
        }
        let mut stored = [false; SCRATCH];
        for (pc, insn) in insns.iter().enumerate() {
            let rest = len - pc - 1;
            let fits = |off: usize| off < rest;
            let slot = || usize::try_from(insn.k).ok().filter(|&k| k < SCRATCH);
            let ok = match insn.code & 0x07 {
                LD | LDX => {
                    let ldx = insn.code & 0x07 == LDX;
                    match (insn.code & 0xe0, insn.code & 0x18) {
                        (IMM | LEN, W) => true,
                        (MEM, W) => slot().is_some_and(|k| stored[k]),
                        // Negative offsets name Linux's ancillary data.
                        (ABS | IND, W | H | B) if !ldx => insn.k < 0x8000_0000,
                        (MSH, B) if ldx => insn.k < 0x8000_0000,
                        _ => false,
                    }
                }
                ST | STX => match slot() {
                    Some(k) if insn.code & 0xf8 == 0 => {
                        stored[k] = true;
                        true
                    }
                    _ => false,
                },
                ALU => {
                    let (op, src) = (insn.code & 0xf0, insn.code & 0x08);
                    insn.code & 0xff00 == 0
                        && insn.code & 0x07 == ALU
                        && match op {
                            NEG => src == K,
                            DIV | MOD => src == X || insn.k != 0,
                            LSH | RSH => src == X || insn.k < 32,
                            ADD | SUB | MUL | OR | AND | XOR => true,
                            _ => false,
                        }
                }
                JMP => match (insn.code & 0xf0, insn.code & 0x08) {
                    (JA, K) => usize::try_from(insn.k).is_ok_and(fits),
                    (JEQ | JGT | JGE | JSET, _) => {
                        fits(usize::from(insn.jt)) && fits(usize::from(insn.jf))
                    }
                    _ => false,
                },
                RET => matches!(insn.code & 0xf8, K | RET_A),
                MISC => matches!(insn.code & 0xf8, TAX | TXA),
                _ => false,
            };
            if !ok || insn.code & 0xff00 != 0 {
                return Err(Invalid);
            }
        }
        // The last instruction returns, so every path does.
        match insns[len - 1].code & 0x07 {
            RET => Ok(Self(insns)),
            _ => Err(Invalid),
        }
    }

    /// Runs the program on `packet` and returns what it returns.
    pub(crate) fn run(&self, packet: &[u8]) -> u32 {
        let (mut a, mut x) = (0u32, 0u32);
        let mut scratch = [0u32; SCRATCH];
        let mut pc = 0;
        // Reads `n` bytes at `at`, big-endian; `None` past the end.
        let load = |at: Option<u32>, n: usize| -> Option<u32> {
            let at = usize::try_from(at?).ok()?;
            let bytes = packet.get(at..at.checked_add(n)?)?;
            Some(bytes.iter().fold(0u32, |v, b| (v << 8) | u32::from(*b)))
        };
        let size = |code: u16| match code & 0x18 {
            H => 2,
            B => 1,
            _ => 4,
        };
        loop {
            let Some(insn) = self.0.get(pc) else { return 0 };
            pc += 1;
            let k = insn.k;
            match insn.code & 0x07 {
                LD => {
                    a = match insn.code & 0xe0 {
                        IMM => k,
                        LEN => packet.len() as u32,
                        MEM => scratch[k as usize],
                        ABS => match load(Some(k), size(insn.code)) {
                            Some(v) => v,
                            None => return 0,
                        },
                        _ => match load(x.checked_add(k), size(insn.code)) {
                            Some(v) => v,
                            None => return 0,
                        },
                    }
                }
                LDX => {
                    x = match insn.code & 0xe0 {
                        IMM => k,
                        LEN => packet.len() as u32,
                        MEM => scratch[k as usize],
                        _ => match load(Some(k), 1) {
                            Some(v) => (v & 0x0f) * 4,
                            None => return 0,
                        },
                    }
                }
                ST => scratch[k as usize] = a,
                STX => scratch[k as usize] = x,
                ALU => {
                    let v = if insn.code & 0x08 == X { x } else { k };
                    a = match insn.code & 0xf0 {
                        ADD => a.wrapping_add(v),
                        SUB => a.wrapping_sub(v),
                        MUL => a.wrapping_mul(v),
                        DIV | MOD if v == 0 => return 0,
                        DIV => a / v,
                        MOD => a % v,
                        OR => a | v,
                        AND => a & v,
                        LSH => a.checked_shl(v).unwrap_or(0),
                        RSH => a.checked_shr(v).unwrap_or(0),
                        NEG => a.wrapping_neg(),
                        _ => a ^ v,
                    }
                }
                JMP => {
                    let v = if insn.code & 0x08 == X { x } else { k };
                    let taken = match insn.code & 0xf0 {
                        JA => {
                            pc += k as usize;
                            continue;
                        }
                        JEQ => a == v,
                        JGT => a > v,
                        JGE => a >= v,
                        _ => a & v != 0,
                    };
                    pc += usize::from(if taken { insn.jt } else { insn.jf });
                }
                RET => return if insn.code & 0x18 == RET_A { a } else { k },
                _ => {
                    if insn.code & 0xf8 == TAX {
                        x = a;
                    } else {
                        a = x;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
