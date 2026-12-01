//! Input variables: what the host must supply before an image can run.
//!
//! `docs/asm.md` §3.2: `.var_f x input` declares a variable the host fills at
//! load time. Strings are input-only carriers — they have no runtime operations
//! and `SEXCITE` copies the value out of `vars_s` — so this module is the whole
//! of their lifetime.
//!
//! Resolution is an `Image` method because the image is the only thing that
//! knows an input's name and type. It is deliberately `no_std`: a device that
//! loads an image from a fixed buffer resolves its inputs the same way a host
//! does.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use thiserror::Error;

use crate::image::{Image, MAX_VAR_TEXT_LEN, VarFlags};
use crate::literal::{parse_f32, parse_i32};

/// The value type an input was declared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    F32,
    I32,
    String,
}

impl InputKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::F32 => "f32",
            Self::I32 => "i32",
            Self::String => "string",
        }
    }
}

/// One declared input, borrowed from the image.
#[derive(Debug, Clone, PartialEq)]
pub struct Input<'i> {
    pub name: &'i str,
    pub kind: InputKind,
    /// `false` when `input = default` supplied a value.
    pub required: bool,
    /// The stored default: the type's zero for a required input.
    pub default: InputValue<'i>,
    /// Index into `vars_f`, `vars_i` or `vars_s`, by `kind`.
    pub target: u32,
}

/// The default (or the canonical zero) of one input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputValue<'i> {
    F32(f32),
    I32(i32),
    Str(&'i str),
}

/// Values the host supplied, spread over the tables the interpreter builds.
///
/// `strings` is sparse: `Some` only for a string variable the host overrode.
/// The interpreter keeps the image's text for every other slot, so the common
/// case allocates nothing per variable.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedInputs {
    pub vars_f: Vec<f32>,
    pub vars_i: Vec<i32>,
    pub strings: Vec<Option<Box<str>>>,
}

/// Why an image's inputs could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InputError {
    #[error("input `{name}` is required but no value was supplied")]
    Missing { name: Box<str> },
    #[error("input `{name}` expects {}, but {value:?} is not one", kind.as_str())]
    BadValue {
        name: Box<str>,
        kind: InputKind,
        value: Box<str>,
    },
    #[error("input `{name}` is {len} bytes, above the {max}-byte limit for a string variable")]
    TooLong {
        name: Box<str>,
        len: usize,
        max: usize,
    },
}

impl Image {
    /// Every declared input, in table order (`vars_f`, `vars_i`, `vars_s`).
    pub fn inputs(&self) -> impl Iterator<Item = Input<'_>> + '_ {
        let f = self
            .vars_f
            .iter()
            .enumerate()
            .filter(|(_, var)| var.flags.is_input())
            .map(|(index, var)| Input {
                name: self.name(var.name),
                kind: InputKind::F32,
                required: !var.flags.has_default(),
                default: InputValue::F32(var.init),
                target: index as u32,
            });
        let i = self
            .vars_i
            .iter()
            .enumerate()
            .filter(|(_, var)| var.flags.is_input())
            .map(|(index, var)| Input {
                name: self.name(var.name),
                kind: InputKind::I32,
                required: !var.flags.has_default(),
                default: InputValue::I32(var.init),
                target: index as u32,
            });
        let s = self
            .vars_s
            .iter()
            .enumerate()
            .filter(|(_, var)| var.flags.is_input())
            .map(|(index, var)| Input {
                name: self.name(var.name),
                kind: InputKind::String,
                required: !var.flags.has_default(),
                default: InputValue::Str(self.name(var.text)),
                target: index as u32,
            });
        f.chain(i).chain(s)
    }

    /// Whether this image declares an input called `name`.
    ///
    /// The CLI uses it to warn about a `--var` no initial image consumes; the
    /// parameter may still be meant for an action an arbiter loads later.
    pub fn declares_input(&self, name: &str) -> bool {
        self.inputs().any(|input| input.name == name)
    }

    /// Apply the host's values to the image's defaults.
    ///
    /// `lookup` returns the raw text the host supplied for a name, or `None`.
    /// A required input with no value is an error; a defaulted input with no
    /// value keeps its default; an extra name in `lookup` is simply never asked
    /// for (it may belong to another image).
    pub fn resolve_inputs<'a>(
        &self,
        mut lookup: impl FnMut(&str) -> Option<&'a str>,
    ) -> Result<ResolvedInputs, InputError> {
        let mut vars_f: Vec<f32> = self.vars_f.iter().map(|var| var.init).collect();
        let mut vars_i: Vec<i32> = self.vars_i.iter().map(|var| var.init).collect();
        let mut strings: Vec<Option<Box<str>>> = vec![None; self.vars_s.len()];

        for input in self.inputs() {
            let Some(raw) = lookup(input.name) else {
                if input.required {
                    return Err(InputError::Missing {
                        name: input.name.into(),
                    });
                }
                continue;
            };

            match input.kind {
                InputKind::F32 => {
                    vars_f[input.target as usize] =
                        parse_f32(raw).ok_or_else(|| InputError::BadValue {
                            name: input.name.into(),
                            kind: input.kind,
                            value: raw.into(),
                        })?;
                }
                InputKind::I32 => {
                    vars_i[input.target as usize] =
                        parse_i32(raw).ok_or_else(|| InputError::BadValue {
                            name: input.name.into(),
                            kind: input.kind,
                            value: raw.into(),
                        })?;
                }
                InputKind::String => {
                    if raw.len() > MAX_VAR_TEXT_LEN {
                        return Err(InputError::TooLong {
                            name: input.name.into(),
                            len: raw.len(),
                            max: MAX_VAR_TEXT_LEN,
                        });
                    }
                    strings[input.target as usize] = Some(raw.into());
                }
            }
        }

        Ok(ResolvedInputs {
            vars_f,
            vars_i,
            strings,
        })
    }
}

/// The flags a writer uses for a required input.
pub const REQUIRED_INPUT: VarFlags = VarFlags::INPUT;
/// The flags a writer uses for an input with a default.
pub const DEFAULTED_INPUT: VarFlags = VarFlags::defaulted_input();

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::{Image, MAX_VAR_TEXT_LEN, VarFlags};
    use crate::load::VerifiedImage;
    use cyberspine_isa::OpCode;
    use cyberspine_rig::Name;

    fn name(text: &str) -> Name {
        Name::new(text).expect("test name")
    }

    fn image() -> Image {
        let mut image = Image::new(vec![cyberspine_isa::Insn::new(OpCode::Halt)]);
        image.push_var_f(&name("gain"), 0.0, VarFlags::INPUT);
        image.push_var_i(&name("slot"), 7, VarFlags::defaulted_input());
        image.push_var_s(&name("item"), "sword", VarFlags::defaulted_input());
        image
    }

    #[test]
    fn defaults_are_used_when_the_host_says_nothing() {
        let resolved = image()
            .resolve_inputs(|_| None)
            .expect_err("gain is required");
        assert!(matches!(resolved, InputError::Missing { .. }));

        let image = image();
        let resolved = image
            .resolve_inputs(|name| (name == "gain").then_some("0.5"))
            .expect("gain supplied");
        assert_eq!(resolved.vars_f, [0.5]);
        assert_eq!(resolved.vars_i, [7]);
        assert_eq!(resolved.strings, [None]);
    }

    #[test]
    fn a_supplied_value_overrides_the_default() {
        let image = image();
        let resolved = image
            .resolve_inputs(|name| match name {
                "gain" => Some("2"),
                "slot" => Some("3"),
                "item" => Some("bow"),
                _ => None,
            })
            .expect("all supplied");
        assert_eq!(resolved.vars_f, [2.0]);
        assert_eq!(resolved.vars_i, [3]);
        assert_eq!(resolved.strings[0].as_deref(), Some("bow"));
    }

    #[test]
    fn a_bad_value_names_the_input_and_its_type() {
        let image = image();
        let error = image
            .resolve_inputs(|name| (name == "gain").then_some("sword"))
            .expect_err("gain is not a number");
        assert!(matches!(
            error,
            InputError::BadValue {
                kind: InputKind::F32,
                ..
            }
        ));
    }

    #[test]
    fn a_string_value_at_the_text_cap_is_accepted_and_one_byte_more_is_not() {
        let image = image();
        let exact = "x".repeat(MAX_VAR_TEXT_LEN);
        let resolved = image
            .resolve_inputs(|name| match name {
                "gain" => Some("1"),
                "item" => Some(&exact),
                _ => None,
            })
            .expect("the cap is inclusive");
        assert_eq!(resolved.strings[0].as_deref(), Some(exact.as_str()));

        let long = "x".repeat(MAX_VAR_TEXT_LEN + 1);
        let error = image
            .resolve_inputs(|name| match name {
                "gain" => Some("1"),
                "item" => Some(&long),
                _ => None,
            })
            .expect_err("the value is one byte above the cap");
        assert!(
            matches!(
                error,
                InputError::TooLong {
                    len,
                    max: MAX_VAR_TEXT_LEN,
                    ..
                } if len == MAX_VAR_TEXT_LEN + 1
            ),
            "{error:?}"
        );
    }

    #[test]
    fn inputs_are_not_part_of_the_default_when_not_declared() {
        let mut image = Image::new(vec![cyberspine_isa::Insn::new(OpCode::Halt)]);
        image.push_var_f(&name("plain"), 1.5, VarFlags::NONE);
        assert_eq!(image.inputs().count(), 0);
        let resolved = image.resolve_inputs(|_| None).expect("no inputs");
        assert_eq!(resolved.vars_f, [1.5]);
    }

    #[test]
    fn a_verified_image_resolves_the_same_way() {
        let image = image();
        let verified = VerifiedImage::verify(image).expect("valid image");
        assert!(verified.declares_input("gain"));
        assert!(!verified.declares_input("missing"));
        assert!(verified.image().resolve_inputs(|_| None).is_err());
    }
}
