use super::*;

const fn stmt(code: u16, k: u32) -> Insn {
    Insn {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Insn {
    Insn { code, jt, jf, k }
}

fn program(insns: &[Insn]) -> Program {
    Program::new(insns.to_vec()).unwrap()
}

#[test]
fn loads_read_the_packet_big_endian_and_fail_past_its_end() {
    let packet = [0x12, 0x34, 0x56, 0x78, 0x9a];
    let ret = stmt(RET | RET_A, 0);
    for (load, want) in [
        (stmt(LD | W | ABS, 1), 0x3456_789a),
        (stmt(LD | H | ABS, 3), 0x789a),
        (stmt(LD | B | ABS, 4), 0x9a),
        (stmt(LD | W | ABS, 2), 0),
        (stmt(LD | B | ABS, 5), 0),
        (stmt(LD | W | LEN, 0), 5),
        (stmt(LD | IMM, 7), 7),
    ] {
        assert_eq!(program(&[load, ret]).run(&packet), want, "{load:?}");
    }
    // Indirect: X + k.
    let ind = [stmt(LDX | IMM, 2), stmt(LD | H | IND, 1), ret];
    assert_eq!(program(&ind).run(&packet), 0x789a);
    let past = [stmt(LDX | IMM, u32::MAX), stmt(LD | B | IND, 1), ret];
    assert_eq!(program(&past).run(&packet), 0);
    // The IP header length idiom: 4 * (P[k] & 0xf).
    let msh = [stmt(LDX | B | MSH, 0), stmt(MISC | TXA, 0), ret];
    assert_eq!(program(&msh).run(&[0x45]), 20);
}

#[test]
fn alu_jumps_and_scratch_words() {
    // A = ((len * 3) - 1) ^ 0xf0, through X and a scratch word.
    let p = program(&[
        stmt(LD | W | LEN, 0),
        stmt(ALU | MUL | K, 3),
        stmt(ALU | SUB | K, 1),
        stmt(ST, 4),
        stmt(LDX | IMM, 0xf0),
        stmt(LD | MEM, 4),
        stmt(ALU | XOR | X, 0),
        stmt(RET | RET_A, 0),
    ]);
    assert_eq!(p.run(&[0; 5]), 14 ^ 0xf0);
    // Division by a zero X ends with 0.
    let div = program(&[stmt(LD | IMM, 9), stmt(ALU | DIV | X, 0), stmt(RET | K, 1)]);
    assert_eq!(div.run(&[]), 0);
    // Conditional jumps count from the next instruction.
    let p = program(&[
        stmt(LD | B | ABS, 0),
        jump(JMP | JSET | K, 0x80, 0, 2),
        jump(JMP | JGT | K, 0x90, 0, 1),
        stmt(RET | K, 2),
        stmt(JMP | JA, 1),
        stmt(RET | K, 3),
        stmt(RET | K, 1),
    ]);
    assert_eq!(p.run(&[0x01]), 1);
    assert_eq!(p.run(&[0x85]), 1);
    assert_eq!(p.run(&[0x95]), 2);
}

#[test]
fn programs_linux_refuses_fail_to_attach() {
    let ret = stmt(RET | K, 0);
    for bad in [
        vec![],
        vec![stmt(LD | IMM, 0)],
        vec![jump(JMP | JEQ | K, 0, 1, 0), ret],
        vec![stmt(JMP | JA, 1), ret],
        vec![stmt(ALU | DIV | K, 0), ret],
        vec![stmt(ALU | LSH | K, 32), ret],
        vec![stmt(LD | MEM, 0), ret],
        vec![stmt(ST, 16), ret],
        vec![stmt(LD | W | ABS, 0xffff_f000), ret],
        vec![stmt(RET | X, 0)],
        vec![stmt(0x7fff, 0), ret],
        vec![ret; MAX_LEN + 1],
    ] {
        assert_eq!(Program::new(bad.clone()), Err(Invalid), "{bad:?}");
    }
    Program::new(vec![ret; MAX_LEN]).unwrap();
}
