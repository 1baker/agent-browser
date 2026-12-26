use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

const ESCAPE_DELAY: Duration = Duration::from_millis(50);
const PASTE_END: &[u8] = b"\x1b[201~";
const PASTE_LIMIT: usize = 10_000;
const SH: u8 = 1;
const ALT: u8 = 2;
const CTRL: u8 = 4;

pub(super) enum Event {
    Key(u32, u8),
    Paste(VecDeque<char>),
    Mouse { x: u16, y: u16, kind: Mouse },
    Quit,
    LongPaste,
}

#[derive(Clone, Copy)]
pub(super) enum Mouse {
    Down(u8),
    Up(u8),
    Wheel(u8),
    Move,
}

#[derive(Default)]
pub(super) struct Decoder {
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Escape(Instant),
    Sequence {
        prefix: u8,
        body: Vec<u8>,
        overflow: bool,
    },
    String {
        escaped: bool,
    },
    Utf8 {
        bytes: Vec<u8>,
        size: usize,
        modifiers: u8,
    },
    Paste {
        bytes: Vec<u8>,
        end: usize,
        overflow: bool,
    },
}

impl Decoder {
    pub(super) fn at_boundary(&self) -> bool {
        matches!(self.state, State::Ground)
    }

    pub(super) fn expire(&mut self, now: Instant) -> Option<Event> {
        if matches!(self.state, State::Escape(at) if now >= at) {
            self.state = State::Ground;
            return Some(Event::Key(0xff1b, 0));
        }
        None
    }

    pub(super) fn feed(&mut self, byte: u8, now: Instant) -> Option<Event> {
        match &mut self.state {
            State::Ground => self.start(byte, 0, now),
            State::Escape(_) => {
                self.state = match byte {
                    0x1b => {
                        self.state = State::Ground;
                        return Some(Event::Key(0xff1b, ALT));
                    }
                    b'[' | b'O' | b'N' => State::Sequence {
                        prefix: byte,
                        body: Vec::new(),
                        overflow: false,
                    },
                    b']' | b'P' | b'X' | b'^' | b'_' => State::String { escaped: false },
                    // ESC intermediates are escape sequences, not Alt text.
                    0x20..=0x2f => State::Sequence {
                        prefix: 0,
                        body: Vec::new(),
                        overflow: false,
                    },
                    _ => return self.start(byte, ALT, now),
                };
                None
            }
            State::Sequence {
                prefix,
                body,
                overflow,
            } => {
                if !(0x40..=0x7e).contains(&byte)
                    || (*prefix == b'[' && body.is_empty() && byte == b'[')
                {
                    if body.len() < 64 {
                        body.push(byte);
                    } else {
                        *overflow = true;
                    }
                    return None;
                }
                let prefix = *prefix;
                let overflow = *overflow;
                let body = std::mem::take(body);
                self.state = State::Ground;
                if overflow {
                    return None;
                }
                if prefix == b'[' && byte == b'~' && body == b"200" {
                    self.state = State::Paste {
                        bytes: Vec::new(),
                        end: 0,
                        overflow: false,
                    };
                    return None;
                }
                sequence(prefix, &body, byte)
            }
            State::String { escaped } => {
                if matches!(byte, 7 | 0x9c) || (*escaped && byte == b'\\') {
                    self.state = State::Ground;
                } else {
                    *escaped = byte == 0x1b;
                }
                None
            }
            State::Utf8 {
                bytes,
                size,
                modifiers,
            } => {
                if !(0x80..=0xbf).contains(&byte) {
                    return self.start(byte, 0, now);
                }
                bytes.push(byte);
                if bytes.len() < *size {
                    return None;
                }
                let event = std::str::from_utf8(bytes)
                    .ok()
                    .and_then(|text| text.chars().next())
                    .map(|ch| Event::Key(keysym(ch), *modifiers));
                self.state = State::Ground;
                event
            }
            State::Paste {
                bytes,
                end,
                overflow,
            } => {
                if !*overflow {
                    bytes.push(byte);
                    if bytes.len() > 4 * PASTE_LIMIT + PASTE_END.len() {
                        *overflow = true;
                        bytes.clear();
                    }
                }
                if byte == PASTE_END[*end] {
                    *end += 1;
                } else {
                    *end = usize::from(byte == PASTE_END[0]);
                }
                if *end != PASTE_END.len() {
                    return None;
                }
                let event = if *overflow {
                    Some(Event::LongPaste)
                } else {
                    let text = std::str::from_utf8(&bytes[..bytes.len() - PASTE_END.len()]).ok();
                    text.map(|text| {
                        let chars: VecDeque<_> = text.chars().take(PASTE_LIMIT + 1).collect();
                        if chars.len() > PASTE_LIMIT {
                            Event::LongPaste
                        } else {
                            Event::Paste(chars)
                        }
                    })
                };
                self.state = State::Ground;
                event
            }
        }
    }

    fn start(&mut self, byte: u8, modifiers: u8, now: Instant) -> Option<Event> {
        self.state = State::Ground;
        let key = match byte {
            0x1b => {
                self.state = State::Escape(now + ESCAPE_DELAY);
                return None;
            }
            0x1d if modifiers == 0 => return Some(Event::Quit),
            0x8e | 0x8f | 0x9b => {
                let prefix = match byte {
                    0x8e => b'N',
                    0x8f => b'O',
                    _ => b'[',
                };
                self.state = State::Sequence {
                    prefix,
                    body: Vec::new(),
                    overflow: false,
                };
                return None;
            }
            0x90 | 0x98 | 0x9d..=0x9f => {
                self.state = State::String { escaped: false };
                return None;
            }
            b'\r' | b'\n' => (0xff0d, modifiers),
            b'\t' => (0xff09, modifiers),
            0x7f | 0x08 => (0xff08, modifiers),
            0 => (u32::from(b' '), modifiers | CTRL),
            1..=26 => (u32::from(b'a' + byte - 1), modifiers | CTRL),
            28..=31 => (u32::from(b'\\' + byte - 28), modifiers | CTRL),
            0x20..=0x7e => (u32::from(byte), modifiers),
            0xc2..=0xf4 => {
                self.state = State::Utf8 {
                    bytes: vec![byte],
                    size: byte.leading_ones() as usize,
                    modifiers,
                };
                return None;
            }
            _ => return None,
        };
        Some(Event::Key(key.0, key.1))
    }
}

pub(super) fn keysym(ch: char) -> u32 {
    match ch {
        '\r' | '\n' => 0xff0d,
        '\t' => 0xff09,
        '€' => 0x20ac,
        ch if ch <= '\u{ff}' => u32::from(ch),
        ch => 0x0100_0000 | u32::from(ch),
    }
}

fn sequence(prefix: u8, body: &[u8], end: u8) -> Option<Event> {
    if prefix == b'[' && matches!(end, b'M' | b'm') {
        let mut args = std::str::from_utf8(body.strip_prefix(b"<")?)
            .ok()?
            .split(';');
        let mask: u8 = args.next()?.parse().ok()?;
        let x: u16 = args.next()?.parse().ok()?;
        let y: u16 = args.next()?.parse().ok()?;
        if args.next().is_some() || x == 0 || y == 0 {
            return None;
        }
        let button = (mask & 3) + 1;
        let kind = match (mask & !28, end) {
            (0..=2, b'M') => Mouse::Down(button),
            (0..=2, b'm') => Mouse::Up(button),
            (32..=35, b'M') => Mouse::Move,
            (64..=65, b'M') => Mouse::Wheel(button + 3),
            _ => return None,
        };
        return Some(Event::Mouse { x, y, kind });
    }
    if prefix == b'[' && body == b"[" && matches!(end, b'A'..=b'E') {
        return Some(Event::Key(0xffbe + u32::from(end - b'A'), 0));
    }
    if !matches!(prefix, b'[' | b'O') {
        return None;
    }
    let body = std::str::from_utf8(body).ok()?;
    let mut parts = body.split(';');
    let argument = parts.next()?;
    let modifiers = match parts.next() {
        Some(value) => value
            .parse::<u8>()
            .ok()?
            .checked_sub(1)
            .filter(|n| *n < 8)?,
        None => 0,
    };
    let character = if prefix == b'[' && end == b'~' && argument == "27" {
        Some(parts.next()?.parse::<u32>().ok()?)
    } else if prefix == b'[' && end == b'u' {
        Some(argument.parse::<u32>().ok()?)
    } else {
        None
    };
    if parts.next().is_some() {
        return None;
    }
    if let Some(code) = character {
        let key = match code {
            8 | 127 => 0xff08,
            9 => 0xff09,
            13 => 0xff0d,
            27 => 0xff1b,
            code if code >= 32 => keysym(char::from_u32(code)?),
            _ => return None,
        };
        return Some(Event::Key(key, modifiers));
    }
    let key = if end == b'~' {
        match argument {
            "1" | "7" => 0xff50,
            "3" => 0xffff,
            "4" | "8" => 0xff57,
            "5" => 0xff55,
            "6" => 0xff56,
            "11" => 0xffbe,
            "12" => 0xffbf,
            "13" => 0xffc0,
            "14" => 0xffc1,
            "15" => 0xffc2,
            "17" => 0xffc3,
            "18" => 0xffc4,
            "19" => 0xffc5,
            "20" => 0xffc6,
            "21" => 0xffc7,
            "23" => 0xffc8,
            "24" => 0xffc9,
            _ => return None,
        }
    } else {
        if !matches!(argument, "" | "1") {
            return None;
        }
        match end {
            b'A' => 0xff52,
            b'B' => 0xff54,
            b'C' => 0xff53,
            b'D' => 0xff51,
            b'H' => 0xff50,
            b'F' => 0xff57,
            b'P'..=b'S' => 0xffbe + u32::from(end - b'P'),
            b'Z' => return Some(Event::Key(0xff09, modifiers | SH)),
            _ => return None,
        }
    };
    Some(Event::Key(key, modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_view_input_escape_sequences_and_modifiers() {
        let mut decoder = Decoder::default();
        let start = Instant::now();
        let collect = |decoder: &mut Decoder, bytes: &[u8]| {
            bytes
                .iter()
                .filter_map(|byte| decoder.feed(*byte, start))
                .map(|event| match event {
                    Event::Key(symbol, modifiers) => (symbol, modifiers),
                    _ => panic!("expected a key"),
                })
                .collect::<Vec<_>>()
        };

        assert!(collect(&mut decoder, b"\x1b").is_empty());
        assert!(decoder.expire(start + Duration::from_millis(49)).is_none());
        assert!(matches!(
            decoder.expire(start + ESCAPE_DELAY),
            Some(Event::Key(0xff1b, 0))
        ));
        assert_eq!(
            collect(&mut decoder, b"\x1b[?90z\x1b]0;ignored\x07\x9b90z\x1b(B"),
            []
        );
        assert_eq!(
            collect(&mut decoder, b"\x1b[H\x1b[F\x1b[5~\x1b[6~\x1b[3~\x1b[Z"),
            [
                (0xff50, 0),
                (0xff57, 0),
                (0xff55, 0),
                (0xff56, 0),
                (0xffff, 0),
                (0xff09, SH)
            ]
        );
        assert_eq!(
            collect(
                &mut decoder,
                b"\x1bOP\x1b[[B\x1b[24~\x1b[1;8A\x1bb\x1b[27;3;97~\x1b[97;5u"
            ),
            [
                (0xffbe, 0),
                (0xffbf, 0),
                (0xffc9, 0),
                (0xff52, SH | ALT | CTRL),
                (u32::from(b'b'), ALT),
                (u32::from(b'a'), ALT),
                (u32::from(b'a'), CTRL)
            ]
        );
    }
}
