use regex::Regex;
use serde::Serialize;
use std::{ops::Range, sync::OnceLock};

// Match the whole numeric run before validating its shape. Taking a suffix
// could otherwise turn an ISBN, version, or overlong number into a match.
pub(super) const CANDIDATE: &str =
    r"[+]?(?:[0-9]+|\([0-9]{2,4}\))(?:[ .-](?:[0-9]+|\([0-9]{2,4}\)))*";

// Kept ASCII and passed to the DOM with the candidate regex.
pub(super) const PHONE_FORMAT: &str = r"^(?:\+[0-9]{10,15}|(?:\+[0-9]{1,3}[ .-])?(?:[0-9]{2,4}|\([0-9]{2,4}\))(?:[ .-][0-9]{2,4}){1,3})$";

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Validator {
    Text,
    Phone,
    Card,
}

impl Validator {
    pub(super) fn accepts(self, text: &str, range: Range<usize>) -> bool {
        if self == Self::Text {
            return !range.is_empty();
        }
        let mut before = text[..range.start].chars().rev();
        let mut after = text[range.end..].chars();
        let left = before.next();
        let right = after.next();
        if [left, right]
            .into_iter()
            .flatten()
            .any(|ch| ch.is_alphanumeric() || matches!(ch, '/' | '$' | '+' | '-'))
            || (left == Some(':') && before.next().is_some_and(|ch| ch.is_ascii_digit()))
            || (right == Some(':') && after.next().is_some_and(|ch| ch.is_ascii_digit()))
        {
            return false;
        }

        let candidate = &text[range];
        let digits = candidate.bytes().filter(u8::is_ascii_digit);
        let count = digits.clone().count();
        match self {
            Self::Text => true,
            Self::Phone => {
                static FORMAT: OnceLock<Regex> = OnceLock::new();
                let format = FORMAT.get_or_init(|| Regex::new(PHONE_FORMAT).expect("phone format"));
                (10..=15).contains(&count) && format.is_match(candidate)
            }
            Self::Card => {
                (13..=19).contains(&count)
                    && candidate
                        .bytes()
                        .all(|ch| ch.is_ascii_digit() || matches!(ch, b' ' | b'-'))
                    && digits
                        .rev()
                        .enumerate()
                        .map(|(index, digit)| {
                            let digit = digit - b'0';
                            if index % 2 == 0 {
                                digit as u32
                            } else {
                                let doubled = digit * 2;
                                (doubled / 10 + doubled % 10) as u32
                            }
                        })
                        .sum::<u32>()
                        .is_multiple_of(10)
            }
        }
    }
}
