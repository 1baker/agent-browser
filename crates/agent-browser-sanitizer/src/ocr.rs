use crate::INCONCLUSIVE;
use image::{imageops::FilterType, DynamicImage, ImageFormat};
use std::io::Cursor;

#[derive(Clone, Copy)]
pub(super) struct WordBox {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

impl WordBox {
    pub(super) fn enlarged_png(self, image: &DynamicImage) -> Result<Vec<u8>, &'static str> {
        const MARGIN: u32 = 2;
        let right = self.left.checked_add(self.width).ok_or(INCONCLUSIVE)?;
        let bottom = self.top.checked_add(self.height).ok_or(INCONCLUSIVE)?;
        if self.width == 0 || self.height == 0 || right > image.width() || bottom > image.height() {
            return Err(INCONCLUSIVE);
        }
        let left = self.left.saturating_sub(MARGIN);
        let top = self.top.saturating_sub(MARGIN);
        let width = right.saturating_add(MARGIN).min(image.width()) - left;
        let height = bottom.saturating_add(MARGIN).min(image.height()) - top;
        let enlarged_width = width.checked_mul(3).ok_or(INCONCLUSIVE)?;
        let enlarged_height = height.checked_mul(3).ok_or(INCONCLUSIVE)?;
        // OCR originally identified this as one word. Refuse oversized crops
        // before allocating the enlarged pixels.
        if u64::from(enlarged_width) * u64::from(enlarged_height) > 4_000_000 {
            return Err(INCONCLUSIVE);
        }
        let enlarged = image.crop_imm(left, top, width, height).resize_exact(
            enlarged_width,
            enlarged_height,
            FilterType::Triangle,
        );
        let mut output = Cursor::new(Vec::new());
        enlarged
            .write_to(&mut output, ImageFormat::Png)
            .map_err(|_| INCONCLUSIVE)?;
        Ok(output.into_inner())
    }
}

pub(super) const HEADER: &str =
    "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext";

pub(super) struct Word<'a> {
    pub text: &'a str,
    pub confidence: f64,
    pub bounds: WordBox,
    /// Page, block, paragraph and line numbers.
    pub line: [&'a str; 4],
}

pub(super) fn parse_tsv(tsv: &str) -> Result<Vec<Word<'_>>, &'static str> {
    let mut lines = tsv.lines();
    if lines.next() != Some(HEADER) {
        return Err(INCONCLUSIVE);
    }
    let mut words = Vec::new();
    let mut saw_blank_word_row = false;
    for line in lines {
        let fields: Vec<_> = line.splitn(12, '\t').collect();
        let [level, coordinates @ .., confidence, word] = fields.as_slice() else {
            return Err(INCONCLUSIVE);
        };
        if coordinates.len() != 9
            || coordinates
                .iter()
                .any(|field| field.parse::<u32>().is_err())
        {
            return Err(INCONCLUSIVE);
        }
        match *level {
            "5" => {
                let confidence = confidence.parse::<f64>().map_err(|_| INCONCLUSIVE)?;
                let text = word.trim();
                let minimum_confidence = if text.is_empty() { -1.0 } else { 0.0 };
                if !(minimum_confidence..=100.0).contains(&confidence) {
                    return Err(INCONCLUSIVE);
                }
                if text.is_empty() {
                    saw_blank_word_row = true;
                    continue;
                }
                let line = [
                    coordinates[0],
                    coordinates[1],
                    coordinates[2],
                    coordinates[3],
                ];
                words.push(Word {
                    text,
                    confidence,
                    bounds: WordBox {
                        left: coordinates[5].parse().map_err(|_| INCONCLUSIVE)?,
                        top: coordinates[6].parse().map_err(|_| INCONCLUSIVE)?,
                        width: coordinates[7].parse().map_err(|_| INCONCLUSIVE)?,
                        height: coordinates[8].parse().map_err(|_| INCONCLUSIVE)?,
                    },
                    line,
                });
            }
            "1" | "2" | "3" | "4" if *confidence == "-1" && word.is_empty() => {}
            _ => return Err(INCONCLUSIVE),
        }
    }
    if saw_blank_word_row && words.is_empty() {
        return Err(INCONCLUSIVE);
    }
    Ok(words)
}

/// Keep punctuation used inside emails, hostnames and site aliases.
pub(super) fn tokens(text: &str) -> impl Iterator<Item = Vec<char>> + '_ {
    all_tokens(text).filter(|token| token.len() >= 4)
}

pub(super) fn all_tokens(text: &str) -> impl Iterator<Item = Vec<char>> + '_ {
    text.split(|character: char| !character.is_alphanumeric() && !".@_-".contains(character))
        .map(|token| token.trim_matches(|character: char| !character.is_alphanumeric()))
        .filter_map(|token| {
            let normalized: Vec<_> = token.chars().flat_map(char::to_lowercase).collect();
            (!normalized.is_empty()).then_some(normalized)
        })
}

/// Compare only the diagonal band that can still be reached in two edits.
pub(super) fn within_two_edits(left: &[char], right: &[char]) -> bool {
    const LIMIT: usize = 2;
    const TOO_FAR: usize = LIMIT + 1;
    if left.len().abs_diff(right.len()) > LIMIT {
        return false;
    }
    let mut previous = vec![TOO_FAR; right.len() + 1];
    let mut current = previous.clone();
    for (column, value) in previous.iter_mut().take(LIMIT + 1).enumerate() {
        *value = column;
    }
    for (index, character) in left.iter().enumerate() {
        let row = index + 1;
        let start = row.saturating_sub(LIMIT).max(1);
        let end = (row + LIMIT).min(right.len());
        current[start - 1] = if start == 1 { row } else { TOO_FAR };
        if end < right.len() {
            current[end + 1] = TOO_FAR;
        }
        for column in start..=end {
            current[column] = (previous[column] + 1)
                .min(current[column - 1] + 1)
                .min(previous[column - 1] + usize::from(*character != right[column - 1]));
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()] <= LIMIT
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORD: &str = "5\t1\t1\t1\t1\t1\t90\t30\t60\t20\t99\tExample";
    const BLANK: &str = "5\t1\t4\t1\t1\t1\t1091\t127\t13\t13\t95.000000\t ";

    #[test]
    fn skips_valid_blank_rows_alongside_words() {
        let tsv = format!("{HEADER}\n{WORD}\n{BLANK}");
        let words = parse_tsv(&tsv).unwrap();
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "Example");
    }

    #[test]
    fn rejects_malformed_rows_even_when_a_valid_word_is_present() {
        for row in [
            "5\t1\t4\t1\t1\t1\t1091\t127\t13\t13\tnan?\t ",
            "5\t1\t4\t1\t1\t1\t1091\t127\t13\t13\t101\t ",
            "5\t1\t4\t1\t1\t1\tbad\t127\t13\t13\t95\t ",
            "5\t1\t4\t1\t1\t1\t1091\t127\t13\t13\t-1\tExample",
            "4\t1\t4\t1\t1\t0\t1091\t127\t13\t13\t-1\tExample",
        ] {
            let tsv = format!("{HEADER}\n{WORD}\n{row}");
            assert_eq!(parse_tsv(&tsv).err(), Some(INCONCLUSIVE), "{row:?}");
        }
    }

    #[test]
    fn rejects_blank_only_word_rows_and_preserves_header_only_input() {
        let tsv = format!("{HEADER}\n{BLANK}\n{BLANK}");
        assert_eq!(parse_tsv(&tsv).err(), Some(INCONCLUSIVE));
        assert!(parse_tsv(HEADER).unwrap().is_empty());
    }
}
