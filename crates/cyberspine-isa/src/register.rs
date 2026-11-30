//! Register classes and the shared register handle (`docs/isa.md` §2.1).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegType {
    Float,
    Int,
}

pub use cyberspine_id::RegId;
