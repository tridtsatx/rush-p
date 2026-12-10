//! Checks the numeric arguments of `printf` before uucore sees them.
//!
//! uucore reports a bad number (`printf %d x`) with `show_error!`: straight to the *process's*
//! stderr, under the host binary's name. The shell can't redirect or capture that, and it isn't
//! worded as bash words it. So the arguments that a numeric conversion (or a `*` width/precision)
//! will read are parsed here first; a bad one is replaced by the value bash prints for it, and
//! reported to the caller, which writes the message to the shell's own stderr.

use std::{convert::Infallible, io, ops::ControlFlow};

use uucore::{
    extendedbigdecimal::ExtendedBigDecimal,
    format::{EscapedChar, FormatArgument, FormatArguments, FormatItem, Spec},
    parser::num_parser::{ExtendedParser, ExtendedParserError},
};

use super::{ParsedFormatItem, run_format};

/// Why a numeric argument isn't a clean number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    /// Not a number, or only its beginning is.
    Invalid,
    /// A number that doesn't fit the conversion.
    OutOfRange,
}

impl Reason {
    /// The wording bash uses.
    pub(super) const fn message(self) -> &'static str {
        match self {
            Self::Invalid => "invalid number",
            Self::OutOfRange => "Numerical result out of range",
        }
    }
}

/// A numeric argument that bash would complain about.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BadNumber {
    /// The argument as given.
    pub arg: String,
    pub reason: Reason,
}

/// How a conversion reads its argument.
#[derive(Clone, Copy)]
enum Kind {
    Signed,
    Unsigned,
    Float,
}

/// Replaces, in `args`, every argument that a numeric conversion reads and that isn't a clean
/// number by the value bash prints for it. Returns what to complain about, in reading order.
pub(super) fn resolve_bad_numbers(
    items: &[ParsedFormatItem],
    args: &mut [FormatArgument],
) -> Vec<BadNumber> {
    let mut bad = vec![];
    for (index, kind) in numeric_reads(items, args.len()) {
        // An argument that was replaced already isn't `Unparsed` any more.
        let Some(FormatArgument::Unparsed(raw)) = args.get(index) else {
            continue;
        };
        let text = raw.to_string_lossy().into_owned();
        let settled = match kind {
            Kind::Signed => settle::<i64>(&text).map(|(n, r)| (FormatArgument::SignedInt(n), r)),
            Kind::Unsigned => {
                settle::<u64>(&text).map(|(n, r)| (FormatArgument::UnsignedInt(n), r))
            }
            Kind::Float => {
                settle::<ExtendedBigDecimal>(&text).map(|(n, r)| (FormatArgument::Float(n), r))
            }
        };
        if let Some((replacement, reason)) = settled {
            if let Some(reason) = reason {
                bad.push(BadNumber { arg: text, reason });
            }
            args[index] = replacement;
        }
    }
    bad
}

/// Parses `text` as uucore does when a conversion reads it. `None` if that works without a
/// complaint, so uucore can be left to do it. Otherwise the value to use instead, and why to
/// complain (`None` when bash accepts it silently).
fn settle<T>(text: &str) -> Option<(T, Option<Reason>)>
where
    T: ExtendedParser + From<u32> + Default,
{
    let quoted = text.starts_with(['\'', '"']);
    let parsed = if quoted {
        char_constant(text)
    } else {
        T::extended_parse(text)
    };
    match parsed {
        Ok(_) => None,
        Err(ExtendedParserError::NotNumeric) => Some((T::default(), Some(Reason::Invalid))),
        // What follows a character constant is ignored without a word, as in bash.
        Err(ExtendedParserError::PartialMatch(n, _)) => {
            Some((n, (!quoted).then_some(Reason::Invalid)))
        }
        Err(ExtendedParserError::Overflow(n) | ExtendedParserError::Underflow(n)) => {
            Some((n, Some(Reason::OutOfRange)))
        }
    }
}

/// The value of a character constant (`'A`, `"A`): that of its first character, 0 for a lone
/// quote. Any further characters are reported as a partial match, to be ignored.
fn char_constant<T>(text: &str) -> Result<T, ExtendedParserError<T>>
where
    T: From<u32>,
{
    let mut chars = text.chars().skip(1);
    let value = T::from(chars.next().map_or(0, u32::from));
    if text.chars().count() == 2 {
        Ok(value)
    } else {
        Err(ExtendedParserError::PartialMatch(value, String::new()))
    }
}

/// The arguments (by index) that the numeric conversions of the format read, in reading order,
/// and how each is read.
///
/// uucore doesn't say which arguments a spec takes (the types of its `*` widths aren't public),
/// so the format is run the way it will be run for real, against arguments that are their own
/// indexes: that leaves the batches and the `%N$` positions to uucore. For the `*`s, a spec is
/// run once more on its own to count how many arguments it takes in all.
fn numeric_reads(items: &[ParsedFormatItem], count: usize) -> Vec<(usize, Kind)> {
    let indexes: Vec<_> = (1..).take(count).map(FormatArgument::UnsignedInt).collect();
    let mut reads = vec![];
    let mut read = |arg: u64, kind| {
        if let Some(index) = usize::try_from(arg).ok().and_then(|n| n.checked_sub(1)) {
            reads.push((index, kind));
        }
    };

    run_format(
        items,
        &indexes,
        |(item, _), args| -> Result<ControlFlow<()>, Infallible> {
            let spec = match item {
                FormatItem::Char(EscapedChar::End) => return Ok(ControlFlow::Break(())),
                FormatItem::Char(_) => return Ok(ControlFlow::Continue(())),
                FormatItem::Spec(spec) => spec,
            };
            let (position, kind) = match spec {
                Spec::Char { position, .. }
                | Spec::String { position, .. }
                | Spec::EscapedString { position }
                | Spec::QuotedString { position } => (position, None),
                Spec::SignedInt { position, .. } => (position, Some(Kind::Signed)),
                Spec::UnsignedInt { position, .. } => (position, Some(Kind::Unsigned)),
                Spec::Float { position, .. } => (position, Some(Kind::Float)),
            };

            // What the spec takes beyond its value are the `*`s, read as integers before it.
            let in_all = args_taken(|a| {
                spec.write(io::sink(), a).ok();
            });
            let value_only = args_taken(|a| {
                a.next_u64(*position);
            });
            for _ in 0..in_all.saturating_sub(value_only) {
                read(args.next_u64(*position), Kind::Signed);
            }
            let value = args.next_u64(*position);
            if let Some(kind) = kind {
                read(value, kind);
            }
            Ok(ControlFlow::Continue(()))
        },
    )
    .unwrap_or_else(|never| match never {});

    reads
}

/// How many arguments `take` reads from a fresh set of them.
fn args_taken(take: impl FnOnce(&mut FormatArguments<'_>)) -> usize {
    // A width, a precision and a value, and one more to read where the next batch would start.
    const SLOTS: usize = 4;
    let slots: Vec<_> = (0..).take(SLOTS).map(FormatArgument::UnsignedInt).collect();
    let mut args = FormatArguments::new(&slots);
    take(&mut args);
    args.start_next_batch();
    match args.peek_arg() {
        Some(FormatArgument::UnsignedInt(n)) => usize::try_from(*n).unwrap_or(SLOTS),
        _ => SLOTS,
    }
}
