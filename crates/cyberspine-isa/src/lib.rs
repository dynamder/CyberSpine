//! The instruction set: the table, the encoding, the jump-offset convention and
//! the floating-point kernel (`docs/isa.md`).
//!
//! This is the bottom layer: `binfmt`, `exec` and `cyberspine-asm` all depend on
//! it, and nothing here knows about images, execution or a platform. It is
//! `#![no_std]` with only `alloc`, so the same table runs on a microcontroller.

#![no_std]

extern crate alloc;

pub mod clock;
pub mod jump;
pub mod math;
pub mod register;

use alloc::borrow::ToOwned;
use alloc::string::String;
use core::str::FromStr;

use thiserror::Error;

use crate::register::{RegId, RegType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegName {
    Rd,
    Ra,
    Rb,
    Rc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmType {
    None,
    F32,
    I32,
    Index,
    JumpOffset,
    /// A quoted reason template; the assembler interns the text and stores the
    /// table index in `imm` (`docs/isa.md` §4.8).
    Text,
    /// A `.var_s` name. `SEXCITE` packs it with the muscle id into `imm`; the
    /// two halves are extracted by [`string_excite_muscle`] /
    /// [`string_excite_var`].
    StrVar,
}

/// The width of one half of a [`SEXCITE`](OpCode::Sexcite) `imm`.
///
/// Both ids are 16 bits, so an image may declare at most `65536` muscles and
/// `65536` string variables (`docs/isa.md` §4.10). The limits are checked by
/// the assembler and the loader; this constant is the one place the split is
/// written down.
pub const EXCITE_ID_BITS: u32 = 16;
pub const EXCITE_ID_LIMIT: u32 = 1 << EXCITE_ID_BITS;

/// Pack the two operands of `SEXCITE` into its single `imm` field.
pub const fn string_excite(muscle: u16, var: u16) -> u32 {
    ((muscle as u32) << EXCITE_ID_BITS) | var as u32
}

pub const fn string_excite_muscle(imm: u32) -> u16 {
    (imm >> EXCITE_ID_BITS) as u16
}

pub const fn string_excite_var(imm: u32) -> u16 {
    (imm & (EXCITE_ID_LIMIT - 1)) as u16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperandParam {
    Reg(RegName, RegType),
    Imm(ImmType),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error("Invalid Operation Code {0}")]
    InvalidOpCode(u8),
}

/// A mnemonic that names no instruction in the ISA table.
///
/// Deliberately **not** a [`DecodeError`] variant: that type is about wire bytes
/// (`word >> 56`), this one is about source spelling. Merging them would produce
/// a variant whose name and payload disagree with how it is used.
///
/// Owns the rejected text instead of borrowing it, so `Err` stays `'static` and
/// the assembler can aggregate errors across lines (`docs/asm.md` §6).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown instruction mnemonic {0:?}")]
pub struct MnemonicError(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub op: OpCode,
    pub rd: RegId,
    pub ra: RegId,
    pub rb: RegId,
    pub rc: RegId,
    pub imm: u32, // Raw bits
}

impl Insn {
    /// An instruction with `op` set and every operand field zero. `encode` writes
    /// only the fields the opcode declares, so this is the all-zero-operand form.
    pub const fn new(op: OpCode) -> Self {
        Self {
            op,
            rd: RegId::ZERO,
            ra: RegId::ZERO,
            rb: RegId::ZERO,
            rc: RegId::ZERO,
            imm: 0,
        }
    }

    pub fn decode(word: u64) -> Result<Insn, DecodeError> {
        let op = OpCode::from_byte((word >> 56) as u8)
            .ok_or(DecodeError::InvalidOpCode((word >> 56) as u8))?;
        let mut insn = Insn {
            op,
            rd: RegId::new(((word >> 50) & RegId::FIELD_MASK) as u8).unwrap_or(RegId::ZERO),
            ra: RegId::new(((word >> 44) & RegId::FIELD_MASK) as u8).unwrap_or(RegId::ZERO),
            rb: RegId::new(((word >> 38) & RegId::FIELD_MASK) as u8).unwrap_or(RegId::ZERO),
            rc: RegId::new(((word >> 32) & RegId::FIELD_MASK) as u8).unwrap_or(RegId::ZERO),
            imm: word as u32,
        };

        if !op.uses(RegName::Rd) {
            insn.rd = RegId::ZERO;
        }
        if !op.uses(RegName::Ra) {
            insn.ra = RegId::ZERO;
        }
        if !op.uses(RegName::Rb) {
            insn.rb = RegId::ZERO;
        }
        if !op.uses(RegName::Rc) {
            insn.rc = RegId::ZERO;
        }
        if op.imm_type() == ImmType::None {
            insn.imm = 0;
        }
        Ok(insn)
    }

    pub fn encode(self) -> u64 {
        let mut w = (self.op.byte() as u64) << 56;
        for operand in self.op.signature() {
            match *operand {
                OperandParam::Reg(RegName::Rd, _) => w |= (self.rd.get() as u64) << 50,
                OperandParam::Reg(RegName::Ra, _) => w |= (self.ra.get() as u64) << 44,
                OperandParam::Reg(RegName::Rb, _) => w |= (self.rb.get() as u64) << 38,
                OperandParam::Reg(RegName::Rc, _) => w |= (self.rc.get() as u64) << 32,
                OperandParam::Imm(ImmType::None) => {}
                OperandParam::Imm(_) => w |= self.imm as u64,
            }
        }
        w
    }

    pub fn imm_f32(self) -> f32 {
        f32::from_bits(self.imm)
    }
    pub fn imm_i32(self) -> i32 {
        self.imm as i32
    }
    pub fn imm_index(self) -> usize {
        self.imm as usize
    }
}

macro_rules! operand {
    (rd F) => {
        OperandParam::Reg(RegName::Rd, RegType::Float)
    };
    (rd I) => {
        OperandParam::Reg(RegName::Rd, RegType::Int)
    };
    (ra F) => {
        OperandParam::Reg(RegName::Ra, RegType::Float)
    };
    (ra I) => {
        OperandParam::Reg(RegName::Ra, RegType::Int)
    };
    (rb F) => {
        OperandParam::Reg(RegName::Rb, RegType::Float)
    };
    (rb I) => {
        OperandParam::Reg(RegName::Rb, RegType::Int)
    };
    (rc F) => {
        OperandParam::Reg(RegName::Rc, RegType::Float)
    };
    (rc I) => {
        OperandParam::Reg(RegName::Rc, RegType::Int)
    };
    (imm F32) => {
        OperandParam::Imm(ImmType::F32)
    };
    (imm I32) => {
        OperandParam::Imm(ImmType::I32)
    };
    (imm Index) => {
        OperandParam::Imm(ImmType::Index)
    };
    (imm JumpOffset) => {
        OperandParam::Imm(ImmType::JumpOffset)
    };
    (imm Text) => {
        OperandParam::Imm(ImmType::Text)
    };
    (imm StrVar) => {
        OperandParam::Imm(ImmType::StrVar)
    };
}

macro_rules! isa_table {
    (
        $(
            $opcode:literal => $variant:ident, $mnemonic:literal, $summary:literal
            $(, ( $reg:ident $reg_type: ident) )*;
        )*
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum OpCode {
            $( $variant, )*
        }

        impl OpCode {
            pub const ALL: &'static [OpCode] = &[ $( OpCode::$variant, )* ];

            pub fn from_byte(b: u8) -> Option<Self> {
                match b {
                    $( $opcode => Some(OpCode::$variant), )*
                    _ => None
                }
            }

            pub fn byte(self) -> u8 {
                match self {
                    $( OpCode::$variant => $opcode, )*
                }
            }

            pub fn mnemonic(self) -> &'static str {
                match self {
                    $( OpCode::$variant => $mnemonic, )*
                }
            }

            pub fn signature(self) -> &'static [OperandParam] {
                match self {
                    $( OpCode::$variant => &[ $( operand!($reg $reg_type) ),* ], )*
                }
            }

            /// The one-line semantics of this opcode.
            ///
            /// `docs/isa.md` §4 renders this column from the table, and a
            /// generated help text uses the same sentence.
            pub fn summary(self) -> &'static str {
                match self {
                    $( OpCode::$variant => $summary, )*
                }
            }

            pub fn imm_type(self) -> ImmType {
                self.signature()
                    .iter()
                    .find_map(|o| match o {
                        OperandParam::Imm(t) => Some(*t),
                        _ => None,
                    })
                    .unwrap_or(ImmType::None)
            }

            pub fn uses(self, reg_name: RegName) -> bool {
                self.signature().iter().any(|o| matches!(o, OperandParam::Reg(n, _) if *n == reg_name))
            }

            pub fn reg_type(self, reg_name: RegName) -> Option<RegType> {
                self.signature().iter().find_map(|o| match o {
                    OperandParam::Reg(n, c) if *n == reg_name => Some(*c),
                    _ => None,
                })
            }
        }

        /// `docs/asm.md` §1 spells the rule out: mnemonics are
        /// **case-insensitive**. Case carries no information for a mnemonic, so
        /// the lookup folds the input rather than making every caller do it.
        ///
        /// Expanding to a `match` instead of scanning `ALL` with `mnemonic()`
        /// buys two things: a duplicated mnemonic in the table trips
        /// `unreachable_patterns` **at compile time** (a scan would only make
        /// the first match silently win), and the lookup no longer depends on
        /// `mnemonic()` staying correct.
        ///
        /// It does depend on the table's canonical spellings being uppercase,
        /// since the folded input is compared against them verbatim: a lowercase
        /// row would silently never match. `tests/opcode.rs` pins that invariant
        /// in `canonical_mnemonics_are_non_empty_uppercase_identifiers`.
        impl FromStr for OpCode {
            type Err = MnemonicError;

            fn from_str(name: &str) -> Result<Self, Self::Err> {
                let folded = name.to_ascii_uppercase();
                match folded.as_str() {
                    $( $mnemonic => Ok(OpCode::$variant), )*
                    _ => Err(MnemonicError(name.to_owned())),
                }
            }
        }
    };


}

// ---------------------------------------------------------------------------
// The ISA table (`docs/isa.md` §4, 50 instructions)
// ---------------------------------------------------------------------------
//
// One row per opcode: `opcode => variant, "MNEMONIC" [, (operand ...)]`.
//
// There is deliberately **no cost column**. The cycle-accounting table is
// retired (`docs/isa.md` §6.5): fuel charges every executed instruction exactly
// 1, so a per-opcode weight is a number with no consumer.

isa_table! {
    // 传送与常量 0x00
    0x00 => Fmovi, "FMOVI", "f[rd] = f32::from_bits(imm)", (rd F), (imm F32);
    0x01 => Imovi, "IMOVI", "i[rd] = imm as i32", (rd I), (imm I32);
    0x02 => Fmov,  "FMOV", "f[rd] = f[ra]",  (rd F), (ra F);
    0x03 => Imov,  "IMOV", "i[rd] = i[ra]",  (rd I), (ra I);

    // 浮点二元 0x10
    0x10 => Fadd, "FADD", "f[rd] = f[ra] + f[rb]", (rd F), (ra F), (rb F);
    0x11 => Fsub, "FSUB", "f[rd] = f[ra] - f[rb]", (rd F), (ra F), (rb F);
    0x12 => Fmul, "FMUL", "f[rd] = f[ra] * f[rb]", (rd F), (ra F), (rb F);
    0x13 => Fdiv, "FDIV", "f[rd] = f[ra] / f[rb]", (rd F), (ra F), (rb F);
    0x14 => Fmin, "FMIN", "IEEE 754 minimum；-0.0 < +0.0，NaN 保持 NaN", (rd F), (ra F), (rb F);
    0x15 => Fmax, "FMAX", "IEEE 754 maximum；-0.0 < +0.0，NaN 保持 NaN", (rd F), (ra F), (rb F);

    // 浮点一元 0x20
    0x20 => Fneg,  "FNEG", "翻转符号位（对 NaN 与 ±0 同样成立）",  (rd F), (ra F);
    0x21 => Fabs,  "FABS", "清符号位",  (rd F), (ra F);
    0x22 => Fsqrt, "FSQRT", "IEEE-754 binary32 正确舍入平方根；ra < 0 → NaN；FSQRT(-0.0) = -0.0", (rd F), (ra F);
    0x23 => Fsin,  "FSIN", "sin(ra)，弧度；非有限输入 → NaN",  (rd F), (ra F);
    0x24 => Fcos,  "FCOS", "cos(ra)，弧度；非有限输入 → NaN",  (rd F), (ra F);
    0x25 => Ffrac, "FFRAC", "ra - floor(ra)，钳制到 [0, 1-2⁻²⁴]；NaN/±Inf → NaN", (rd F), (ra F);

    // 浮点三元 0x30
    0x30 => Fmadd,  "FMADD", "f[rd] = f32(f32(f[ra]*f[rb]) + f[rc])（两次舍入，不是融合乘加）",  (rd F), (ra F), (rb F), (rc F);
    0x31 => Flerp,  "FLERP", "t = f32(f[rb]-f[ra]); u = f32(t*f[rc]); f[rd] = f32(f[ra]+u)",  (rd F), (ra F), (rb F), (rc F);
    0x32 => Fclamp, "FCLAMP", "f[rd] = FMIN(FMAX(f[ra], f[rb]), f[rc])", (rd F), (ra F), (rb F), (rc F);

    // 整数与转换 0x40
    0x40 => Iadd, "IADD", "回绕加", (rd I), (ra I), (rb I);
    0x41 => Isub, "ISUB", "回绕减", (rd I), (ra I), (rb I);
    0x42 => Imul, "IMUL", "回绕乘", (rd I), (ra I), (rb I);
    0x43 => Itof, "ITOF", "f[rd] = f32(i[ra])，超 2²⁴ 丢精度", (rd F), (ra I);
    0x44 => Ftoi, "FTOI", "向零截断；NaN/±Inf → 0；越界饱和到 i32::MIN/MAX", (rd I), (ra F);

    // 控制流 0x50
    0x50 => Jmp,  "JMP", "pc = pc + 1 + off",  (imm JumpOffset);
    0x51 => Ijz,  "IJZ", "i[ra] == 0 → 跳转",  (ra I), (imm JumpOffset);
    0x52 => Ijnz, "IJNZ", "i[ra] != 0 → 跳转", (ra I), (imm JumpOffset);
    0x53 => Flt,  "FLT", "f[ra] < f[rb] → 跳转",  (ra F), (rb F), (imm JumpOffset);
    0x54 => Fle,  "FLE", "f[ra] <= f[rb] → 跳转",  (ra F), (rb F), (imm JumpOffset);
    0x55 => Fgt,  "FGT", "f[ra] > f[rb] → 跳转",  (ra F), (rb F), (imm JumpOffset);
    0x56 => Fge,  "FGE", "f[ra] >= f[rb] → 跳转",  (ra F), (rb F), (imm JumpOffset);
    0x57 => Ilt,  "ILT", "有符号 i[ra] < i[rb] → 跳转",  (ra I), (rb I), (imm JumpOffset);
    0x58 => Ile,  "ILE", "有符号 i[ra] <= i[rb] → 跳转",  (ra I), (rb I), (imm JumpOffset);
    0x59 => Igt,  "IGT", "有符号 i[ra] > i[rb] → 跳转",  (ra I), (rb I), (imm JumpOffset);
    0x5A => Ige,  "IGE", "有符号 i[ra] >= i[rb] → 跳转",  (ra I), (rb I), (imm JumpOffset);
    0x5B => Ieq,  "IEQ", "i[ra] == i[rb] → 跳转",  (ra I), (rb I), (imm JumpOffset);
    0x5C => Ine,  "INE", "i[ra] != i[rb] → 跳转",  (ra I), (rb I), (imm JumpOffset);

    // 输入 0x60
    0x60 => Fsense, "FSENSE", "f[rd] = sensors_f[imm]", (rd F), (imm Index);
    0x61 => Isense, "ISENSE", "i[rd] = sensors_i[imm]", (rd I), (imm Index);

    // 挂起 0x70
    0x70 => Yield, "YIELD", "挂起到下一个 tick，恢复时从下一条指令继续";
    0x71 => Wait,  "WAIT", "挂起 f32::from_bits(imm) 秒，恢复时从下一条指令继续", (imm F32);
    // Raise an interrupt and park until the host decides
    // (`docs/isa.md` §4.8). `imm` is the index of a reason template.
    0x72 => Intr,  "INTR", "提出中断；挂起直到宿主裁决，不会自动恢复", (imm Text);

    // 激发 0x80
    0x80 => Fexcite, "FEXCITE", "pending_values[imm] = f[ra]; pending_mask.set(imm)", (imm Index), (ra F);
    // The integer and string forms are separate opcodes because the register
    // file (or, for strings, the absence of one) has to be decidable from the
    // opcode alone (`docs/isa.md` §11).
    0x81 => Iexcite, "IEXCITE", "pending_values[imm] = i[ra]; pending_mask.set(imm)", (imm Index), (ra I);
    // `imm = muscle:16 | var:16`; the string value is read from `vars_s[var]`.
    0x82 => Sexcite, "SEXCITE", "pending_values[imm.hi] = vars_s[imm.lo]; pending_mask.set(imm.hi)", (imm Index), (imm StrVar);

    // 任务变量 0x90
    0x90 => Fvget, "FVGET", "f[rd] = vars_f[imm]", (rd F), (imm Index);
    0x91 => Fvset, "FVSET", "vars_f[imm] = f[ra]", (imm Index), (ra F);
    0x92 => Ivget, "IVGET", "i[rd] = vars_i[imm]", (rd I), (imm Index);
    0x93 => Ivset, "IVSET", "vars_i[imm] = i[ra]", (imm Index), (ra I);

    // 杂项 0xA0
    0xA0 => Halt, "HALT", "实例完成";
    0xA1 => Nop,  "NOP", "无操作";
    // `published ← pending`, then clear pending. Not a suspend: it does not
    // advance time and does not touch the backend (`docs/isa.md` §4.11, §8.2).
    0xA2 => Flush, "FLUSH", "published ← pending，清空 pending（不挂起）";
}
