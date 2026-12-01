//! The numeric literal grammar, shared by the assembler and the host.
//!
//! `docs/asm.md` §1 defines what a literal means; the CLI's `--var` values and
//! an image's `.var_*` initializers must agree, or the same program would mean
//! two things depending on how it was launched. Keeping the implementation here
//! is what makes that one rule instead of two.
//!
//! The functions take the whole token. A caller that parses a line must split
//! operands first: `1.0.0` is one token and is refused, not "1.0 followed by
//! trailing input".

use alloc::string::String;

/// Split a leading `+`/`-` off, returning `(negative, body)`.
///
/// A second sign is refused here rather than left to the numeric parser:
/// `i64`'s `FromStr` accepts `+-1`, so stripping one sign would let the other
/// through as part of the digits (`docs/asm.md` §1).
fn split_sign(token: &str) -> Option<(bool, &str)> {
    let (negative, body) = match token.as_bytes().first() {
        Some(b'-') => (true, &token[1..]),
        Some(b'+') => (false, &token[1..]),
        _ => (false, token),
    };
    (!body.starts_with(['+', '-'])).then_some((negative, body))
}

/// `docs/asm.md` §1 / §4.1:
/// - decimal is signed and must fit `i32` (`i32::MIN` included);
/// - `0x`/`0o`/`0b` are **u32 bit patterns** reinterpreted as `i32`;
/// - `_` may separate digits (`1_000_000`, `0xFF_FF`).
pub fn parse_i32(token: &str) -> Option<i32> {
    let (negative, body) = split_sign(token)?;
    if body.is_empty() {
        return None;
    }

    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = body.strip_prefix(prefix) {
            let digits = strip_separators(digits)?;
            let bits = u32::from_str_radix(&digits, radix).ok()?;
            let value = bits as i32;
            return Some(if negative {
                value.wrapping_neg()
            } else {
                value
            });
        }
    }

    let body = strip_separators(body)?;
    let magnitude: i64 = body.parse().ok()?;
    let signed = if negative { -magnitude } else { magnitude };
    i32::try_from(signed).ok()
}

/// Removes `_` separators, rejecting a leading, trailing or doubled one.
fn strip_separators(body: &str) -> Option<String> {
    if body.is_empty() {
        return Some(String::new());
    }

    let mut out = String::with_capacity(body.len());
    let mut previous_underscore = true;

    for c in body.chars() {
        if c == '_' {
            if previous_underscore {
                return None;
            }
            previous_underscore = true;
        } else {
            out.push(c);
            previous_underscore = false;
        }
    }

    if previous_underscore {
        return None;
    }
    Some(out)
}

/// `docs/asm.md` §4.1: decimal literals go through `f32::from_str` exactly once
/// (no f64 detour), while `0x…` is the raw `imm` bit pattern.
pub fn parse_f32(token: &str) -> Option<f32> {
    let (negative, body) = split_sign(token)?;

    // `docs/asm.md` §1: `_` separates digits in *integer* literals only. Refused
    // explicitly rather than left to `f32::from_str`, so the rule is a property
    // of the language instead of an accident of the parser underneath.
    if body.contains('_') {
        return None;
    }

    for prefix in ["0x", "0X"] {
        if let Some(digits) = body.strip_prefix(prefix) {
            let bits = u32::from_str_radix(digits, 16).ok()?;
            let value = f32::from_bits(bits);
            return Some(if negative { -value } else { value });
        }
    }

    token.parse::<f32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_accept_decimal_hex_and_separators() {
        assert_eq!(parse_i32("42"), Some(42));
        assert_eq!(parse_i32("-42"), Some(-42));
        assert_eq!(parse_i32("0xFF"), Some(255));
        assert_eq!(parse_i32("0xFFFFFFFF"), Some(-1));
        assert_eq!(parse_i32("1_000"), Some(1000));
        assert_eq!(parse_i32("+-1"), None);
        assert_eq!(parse_i32("1_"), None);
        assert_eq!(parse_i32(""), None);
    }

    #[test]
    fn floats_use_one_rounding_and_hex_is_a_bit_pattern() {
        assert_eq!(parse_f32("1.5"), Some(1.5));
        assert_eq!(parse_f32("-0.25"), Some(-0.25));
        assert_eq!(parse_f32("0x3F800000"), Some(1.0));
        assert_eq!(parse_f32("1_000.5"), None);
        assert_eq!(parse_f32("--1"), None);
    }
}
