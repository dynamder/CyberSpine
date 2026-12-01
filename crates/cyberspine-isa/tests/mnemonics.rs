//! The mnemonic prefix rule (`docs/isa.md` §11).
//!
//! **Contract.** Prefix names the family of the operands an instruction reads:
//! `FADD` reads float registers, `ITOF` reads an integer register, `FMOVI`
//! reads an f32 immediate. The rule is written as "the source's family", not
//! "the destination's", which is what makes `ITOF`/`FTOI` comply without an
//! exception.
//!
//! **Why a test.** The prefix lives only in the string passed to `isa_table!`;
//! nothing in the type system connects it to `signature()`. A new instruction
//! can therefore be added with the wrong prefix and still execute. The rule
//! below derives the expected family from the signature, so the table is checked
//! rather than trusted.
//!
//! Three cases cover every opcode:
//!   1. a register source (`ra`/`rb`/`rc`) ⇒ its family must be unique and the
//!      mnemonic must start with that letter;
//!   2. no register source but a register (`rd`) ⇒ that register's family;
//!   3. no registers at all ⇒ the mnemonic must be one of the seven documented
//!      exceptions, or carry the `S` family (a string-variable source).

use cyberspine_isa::register::RegType;
use cyberspine_isa::{OpCode, OperandParam, RegName};

/// `docs/isa.md` §11: the only mnemonics allowed to carry no family prefix.
const NO_PREFIX: [&str; 7] = ["JMP", "YIELD", "WAIT", "INTR", "HALT", "NOP", "FLUSH"];

fn prefix(family: RegType) -> char {
    match family {
        RegType::Float => 'F',
        RegType::Int => 'I',
    }
}

fn family(operand: &OperandParam) -> Option<RegType> {
    match operand {
        OperandParam::Reg(_, family) => Some(*family),
        _ => None,
    }
}

#[track_caller]
fn assert_prefix(op: OpCode, expected: RegType) {
    let mnemonic = op.mnemonic();
    let expected = prefix(expected);
    assert!(
        mnemonic.starts_with(expected),
        "{mnemonic} ({op:?}) must start with `{expected}`: that is the family of the \
         register it reads",
    );
}

#[test]
fn mnemonic_prefix_names_the_family_the_instruction_reads() {
    for op in OpCode::ALL.iter().copied() {
        let signature = op.signature();

        let mut sources = signature
            .iter()
            .filter(|operand| !matches!(operand, OperandParam::Reg(RegName::Rd, _)))
            .filter_map(family);
        let mut registers = signature.iter().filter_map(family);

        match (sources.next(), registers.next()) {
            (Some(first), _) => {
                assert!(
                    sources.all(|family| family == first),
                    "{} ({op:?}) reads more than one register file; \
                     docs/isa.md §11 requires it to be split into two instructions",
                    op.mnemonic(),
                );
                assert_prefix(op, first);
            }
            (None, Some(first)) => assert_prefix(op, first),
            (None, None) => assert!(
                NO_PREFIX.contains(&op.mnemonic()) || op.mnemonic().starts_with('S'),
                "{} ({op:?}) reads no register but is neither one of the documented \
                 no-prefix instructions nor a string-family instruction",
                op.mnemonic(),
            ),
        }
    }
}

/// The exception list is part of the rule, so it must not grow a prefixed or
/// register-reading instruction by accident.
#[test]
fn the_no_prefix_list_is_exactly_register_free_mnemonics() {
    for name in NO_PREFIX {
        let op = OpCode::ALL
            .iter()
            .find(|op| op.mnemonic() == name)
            .unwrap_or_else(|| panic!("{name:?} is not an opcode"));
        assert!(
            !op.signature()
                .iter()
                .any(|operand| family(operand).is_some()),
            "{name} has a register operand but no family prefix",
        );
    }
}
