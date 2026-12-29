//! Turning a stream of bytes into lines, with a limit on the length of each.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

/// The longest line that stays whole, in bytes and without its line ending. A longer one is split
/// into pieces of about this size.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// How far a cut moves back to stay out of an escape sequence. A longer sequence is cut.
const MAX_ESCAPE_BYTES: usize = 4 * 1024;

const ESC: u8 = 0x1b;

/// A line of output, or one piece of a line that passed [`MAX_LINE_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinePiece {
    /// The text, without the line ending. Bytes that are not UTF-8 are replaced.
    pub text: String,

    /// Where the piece belongs in a split line. `None` for a line that is whole.
    pub split: Option<LineSplit>,
}

/// The place of a piece in the line it was cut from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSplit {
    /// Shared by the pieces of one line, and by no other line of this process.
    pub line: NonZeroU64,

    /// The line starts with this piece.
    pub first: bool,

    /// The line ends with this piece. Every split line has such a piece, unless its reader is
    /// dropped before the line ends.
    pub last: bool,
}

impl LinePiece {
    /// Whether the piece goes on from an earlier one.
    pub fn is_continued(&self) -> bool {
        self.split.is_some_and(|split| !split.first)
    }
}

impl From<String> for LinePiece {
    fn from(text: String) -> Self {
        Self { text, split: None }
    }
}

/// Collects the bytes of one stream into lines, and holds at most one piece of a line.
///
/// A piece is ready once the byte after it is known not to end the line. So a line that never ends
/// comes out as it is printed, and a line of exactly the limit is still whole.
///
/// No cut lands inside a UTF-8 character, or inside an escape sequence of up to
/// [`MAX_ESCAPE_BYTES`].
#[derive(Debug, Default)]
pub struct LineAssembler {
    held: Vec<u8>,

    /// The line that `held` goes on with, once a piece of it has been cut off.
    line: Option<NonZeroU64>,
}

impl LineAssembler {
    /// An assembler at the start of a stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Take bytes from the start of `input`, up to the end of a line or piece.
    ///
    /// Returns how many bytes were taken, which is at least one of a non-empty input, and the line
    /// or piece they completed. Call it again with the rest.
    pub fn take(&mut self, input: &[u8]) -> (usize, Option<LinePiece>) {
        // The byte past the limit says whether the line goes on. When it is a carriage return, the
        // one after it does.
        let wanted = match self.held.len() {
            held if held > MAX_LINE_BYTES => 1,
            held => MAX_LINE_BYTES + 1 - held,
        };
        let input = &input[..input.len().min(wanted)];

        let newline = input.iter().position(|byte| *byte == b'\n');
        let taken = newline.map_or(input.len(), |at| at + 1);
        self.held.extend_from_slice(&input[..taken]);

        let piece = if newline.is_some() {
            Some(self.end_line())
        } else if self.held.len() > MAX_LINE_BYTES && self.held[MAX_LINE_BYTES..] != *b"\r" {
            Some(self.cut())
        } else {
            None
        };

        (taken, piece)
    }

    /// The line left open at the end of the stream, if any.
    pub fn finish(&mut self) -> Option<LinePiece> {
        (!self.held.is_empty()).then(|| self.end_line())
    }

    fn end_line(&mut self) -> LinePiece {
        let text = self.held.strip_suffix(b"\n").unwrap_or(&self.held);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        let text = String::from_utf8_lossy(text).into_owned();
        self.held.clear();

        let split = self.line.take().map(|line| LineSplit {
            line,
            first: false,
            last: true,
        });

        LinePiece { text, split }
    }

    fn cut(&mut self) -> LinePiece {
        let at = cut_point(&self.held, MAX_LINE_BYTES);
        let text = String::from_utf8_lossy(&self.held[..at]).into_owned();
        self.held.drain(..at);

        let first = self.line.is_none();
        let line = *self.line.get_or_insert_with(next_line_id);

        LinePiece {
            text,
            split: Some(LineSplit {
                line,
                first,
                last: false,
            }),
        }
    }
}

fn next_line_id() -> NonZeroU64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);

    NonZeroU64::new(NEXT.fetch_add(1, Ordering::Relaxed)).unwrap_or(NonZeroU64::MIN)
}

/// The place at or a little before `limit` where `bytes` can be cut. `bytes` goes past `limit`.
fn cut_point(bytes: &[u8], limit: usize) -> usize {
    let mut from = limit.saturating_sub(MAX_ESCAPE_BYTES);

    while let Some(at) = bytes[from..limit].iter().position(|byte| *byte == ESC) {
        let start = from + at;
        match escape_length(&bytes[start..limit]) {
            Some(length) => from = start + length,
            None if start > 0 => return start,
            None => break,
        }
    }

    // A character takes at most 4 bytes, so its first byte is at most 3 before the cut. Bytes that
    // are not UTF-8 have no such start, and are cut anywhere.
    let start = (limit.saturating_sub(3)..=limit)
        .rev()
        .find(|&at| !is_utf8_continuation(bytes[at]));

    match start {
        Some(start) if start + utf8_length(bytes[start]) > limit && start > 0 => start,
        _ => limit,
    }
}

fn is_utf8_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

fn utf8_length(first: u8) -> usize {
    match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    }
}

/// The length of the escape sequence that `bytes` starts with, or `None` when it does not end in
/// them. A malformed sequence ends where its bytes stop matching.
fn escape_length(bytes: &[u8]) -> Option<usize> {
    let ends_at = |from: usize, middle: fn(u8) -> bool| {
        bytes[from..]
            .iter()
            .position(|byte| !middle(*byte))
            .map(|at| from + at)
    };

    // The byte that ends a sequence is part of it, unless it could not end one.
    let with_final = |at: usize, finals: std::ops::RangeInclusive<u8>| {
        at + usize::from(finals.contains(&bytes[at]))
    };

    match *bytes.get(1)? {
        b'[' => ends_at(2, |b| matches!(b, 0x20..=0x3f)).map(|at| with_final(at, 0x40..=0x7e)),
        introducer @ (b']' | b'P' | b'X' | b'^' | b'_') => {
            let is_title = introducer == b']';
            let at = 2 + bytes[2..]
                .iter()
                .position(|&byte| byte == ESC || (is_title && byte == 0x07))?;

            if bytes[at] != ESC {
                return Some(at + 1);
            }
            Some(at + 2 * usize::from(*bytes.get(at + 1)? == b'\\'))
        }
        0x20..=0x2f => {
            ends_at(1, |b| matches!(b, 0x20..=0x2f)).map(|at| with_final(at, 0x30..=0x7e))
        }
        0x30..=0x7e => Some(2),
        _ => Some(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `input` through an assembler in chunks of `chunk` bytes.
    fn pieces(input: &[u8], chunk: usize) -> Vec<LinePiece> {
        let mut assembler = LineAssembler::new();
        let mut pieces = Vec::new();

        for mut rest in input.chunks(chunk) {
            while !rest.is_empty() {
                let (taken, piece) = assembler.take(rest);
                assert!(taken > 0, "no progress");
                assert!(assembler.held.len() <= MAX_LINE_BYTES + 2);

                pieces.extend(piece);
                rest = &rest[taken..];
            }
        }
        pieces.extend(assembler.finish());
        assert_eq!(assembler.finish(), None);

        pieces
    }

    /// The text of each piece, with whether it is continued. The chunk size must not matter.
    fn split(input: &[u8]) -> Vec<(String, bool)> {
        let whole = pieces(input, input.len().max(1));
        let shape = |pieces: &[LinePiece]| -> Vec<(String, bool)> {
            pieces
                .iter()
                .map(|piece| (piece.text.clone(), piece.is_continued()))
                .collect()
        };

        for chunk in [1, 7, 4096, MAX_LINE_BYTES, MAX_LINE_BYTES + 1] {
            assert!(shape(&pieces(input, chunk)) == shape(&whole), "{chunk}");
        }
        for piece in &whole {
            assert!(piece.split.is_none_or(|split| !(split.first && split.last)));
        }

        shape(&whole)
    }

    fn lengths(input: &[u8]) -> Vec<(usize, bool)> {
        split(input)
            .into_iter()
            .map(|(text, continued)| (text.len(), continued))
            .collect()
    }

    fn filled(length: usize, end: &str) -> Vec<u8> {
        let mut bytes = vec![b'x'; length];
        bytes.extend_from_slice(end.as_bytes());
        bytes
    }

    #[test]
    fn a_line_is_cut_only_past_the_limit() {
        const MAX: usize = MAX_LINE_BYTES;

        for (input, expected) in [
            (filled(MAX, "\n"), vec![(MAX, false)]),
            (filled(MAX, ""), vec![(MAX, false)]),
            (filled(MAX, "\r\n"), vec![(MAX, false)]),
            (filled(MAX, "\r\nab\n"), vec![(MAX, false), (2, false)]),
            (filled(MAX, "\n\n"), vec![(MAX, false), (0, false)]),
            (filled(MAX - 1, "\r\n"), vec![(MAX - 1, false)]),
            (filled(MAX + 1, "\n"), vec![(MAX, false), (1, true)]),
            (filled(MAX + 1, ""), vec![(MAX, false), (1, true)]),
            (filled(MAX + 1, "\r\n"), vec![(MAX, false), (1, true)]),
            // A carriage return that ends no line is part of it.
            (filled(MAX, "\ry\n"), vec![(MAX, false), (2, true)]),
            (filled(2 * MAX, "\n"), vec![(MAX, false), (MAX, true)]),
            (
                filled(2 * MAX + 5, "\nab\n"),
                vec![(MAX, false), (MAX, true), (5, true), (2, false)],
            ),
        ] {
            let tail = String::from_utf8_lossy(&input[input.len() - 6..]).into_owned();
            assert_eq!(lengths(&input), expected, "{} {tail:?}", input.len());
        }
    }

    #[test]
    fn short_lines_are_as_printed() {
        let expected = [("a", false), ("", false), ("b\rc", false), ("d ", false)]
            .map(|(text, continued)| (text.to_string(), continued));

        assert_eq!(split(b"a\n\nb\rc\r\nd "), expected);
        assert_eq!(split(b""), []);
        assert_eq!(split(b"\n"), [(String::new(), false)]);
    }

    /// Catches a cut inside a character, which turns a valid one into two replacements.
    #[test]
    fn a_cut_at_any_byte_of_a_character_keeps_the_character() {
        for character in ["\u{e9}", "\u{20ac}", "\u{1f600}"] {
            for before in 0..=character.len() {
                let mut input = filled(MAX_LINE_BYTES - before, character);
                input.extend_from_slice(b"tail\n");

                let split = split(&input);

                let whole = before == character.len();
                let at = MAX_LINE_BYTES - if whole { 0 } else { before };
                assert_eq!(split.len(), 2, "{character} {before}");
                assert_eq!(split[0].0.len(), at, "{character} {before}");
                let joined = split[0].0.clone() + &split[1].0;
                assert!(
                    joined.as_bytes() == &input[..input.len() - 1],
                    "{character} {before}"
                );
            }
        }
    }

    #[test]
    fn a_cut_at_any_byte_of_an_escape_sequence_keeps_the_sequence() {
        for sequence in [
            "\x1b[38;2;10;20;30m",
            "\x1b[0 q",
            "\x1b]8;;http://example.com\x07",
            "\x1b]0;title\x1b\\",
            "\x1bPdata\x1b\\",
            "\x1b(0",
            "\x1b7",
        ] {
            for before in 1..=sequence.len() {
                let mut input = filled(MAX_LINE_BYTES - before, sequence);
                input.extend_from_slice(b"tail\n");

                let split = split(&input);

                let (kept, moved) = match before == sequence.len() {
                    true => (sequence, "tail".to_string()),
                    false => ("", format!("{sequence}tail")),
                };
                assert_eq!(split.len(), 2, "{sequence:?} {before}");
                assert!(
                    split[0].0.ends_with(&format!("x{kept}")),
                    "{sequence:?} {before}"
                );
                assert_eq!(split[1], (moved, true), "{sequence:?} {before}");
            }
        }
    }

    /// Catches a cut that waits without end for a sequence to finish, or that makes no progress.
    #[test]
    fn a_long_or_malformed_escape_sequence_is_cut_at_the_limit() {
        let mut endless = b"\x1b]0;".to_vec();
        endless.resize(3 * MAX_LINE_BYTES, b'x');
        assert_eq!(
            lengths(&endless),
            [
                (MAX_LINE_BYTES, false),
                (MAX_LINE_BYTES, true),
                (MAX_LINE_BYTES, true)
            ]
        );

        let mut late = filled(MAX_LINE_BYTES - MAX_ESCAPE_BYTES - 1, "\x1b]0;");
        late.resize(MAX_LINE_BYTES + 9, b'x');
        assert_eq!(lengths(&late), [(MAX_LINE_BYTES, false), (9, true)]);

        // Text follows the bytes of a broken sequence, so the cut need not move.
        let broken = filled(MAX_LINE_BYTES - 6, "\x1b[3\u{e9}xxxx\n");
        assert_eq!(lengths(&broken), [(MAX_LINE_BYTES, false), (3, true)]);
    }

    /// Catches a cut that adds replacement characters to bytes that are not UTF-8, or that takes
    /// them for the start of a character.
    #[test]
    fn bytes_that_are_not_utf8_are_replaced_as_in_a_whole_line() {
        assert_eq!(split(b"a\xffb\n"), [("a\u{fffd}b".to_string(), false)]);

        for bad in [
            &b"\xff\xff\xff\xff"[..],
            b"\x80\x80\x80\x80\x80",
            b"\xe2\x82",
        ] {
            for before in 0..=bad.len() {
                let mut input = vec![b'x'; MAX_LINE_BYTES - before];
                input.extend_from_slice(bad);
                input.extend_from_slice(b"tail\n");

                let split = split(&input);

                assert_eq!(split.len(), 2, "{bad:?} {before}");
                let joined = split[0].0.clone() + &split[1].0;
                let whole = String::from_utf8_lossy(&input[..input.len() - 1]);
                assert!(joined == whole, "{bad:?} {before}");
            }
        }
    }

    #[test]
    fn the_pieces_of_a_line_share_an_id_and_say_where_they_belong() {
        let mut input = filled(2 * MAX_LINE_BYTES + 1, "\nshort\n");
        input.extend(filled(MAX_LINE_BYTES + 1, "\n"));

        let split: Vec<_> = pieces(&input, 8192)
            .into_iter()
            .map(|piece| piece.split)
            .collect();

        let places: Vec<_> = split
            .iter()
            .map(|split| split.map(|split| (split.first, split.last)))
            .collect();
        assert_eq!(
            places,
            [
                Some((true, false)),
                Some((false, false)),
                Some((false, true)),
                None,
                Some((true, false)),
                Some((false, true)),
            ]
        );

        let line = |at: usize| split[at].unwrap().line;
        assert!(line(0) == line(1) && line(1) == line(2));
        assert_eq!(line(4), line(5));
        assert_ne!(line(0), line(4));
    }

    /// Catches an assembler that keeps what it has handed on.
    #[test]
    fn a_line_that_never_ends_is_held_one_piece_at_a_time() {
        let mut assembler = LineAssembler::new();
        let chunk = [b'x'; 8192];
        let mut printed = 0;

        for _ in 0..512 {
            let mut rest = &chunk[..];
            while !rest.is_empty() {
                let (taken, piece) = assembler.take(rest);
                printed += piece.map_or(0, |piece| piece.text.len());
                rest = &rest[taken..];
            }
        }

        assert_eq!(printed + assembler.held.len(), 512 * 8192);
        assert!(assembler.held.capacity() <= 4 * MAX_LINE_BYTES);
    }
}
