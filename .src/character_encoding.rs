//! Character encoding: text in the far end's encoding read into UTF-8 on
//! receive, and UTF-8 written in the far end's on send, a piece at a time.
//! Strict both ways (ADR-0038, amendment 2026-09-26): bytes that are not
//! the named encoding, and a character the named encoding cannot write,
//! are refused, never replaced, because a replacement character is a
//! payload silently changed.
//!
//! The encodings are the WHATWG Encoding Standard's, by any of its labels
//! (`windows-1252`, `iso-8859-1`, `shift_jis`, …), through the estate's one
//! decoding of them, `codec::charset`, which the XML reader's edge reads
//! through too; the Unicode forms that standard does not write — UTF-16
//! out, and UTF-32 both ways — are `codec::unicode`'s. A byte
//! order mark is carried over as U+FEFF, for Text Normalization to keep or
//! remove.

use std::io::{Read, Write};

use codec::charset::{Charset, Decoded, Encoded};
use codec::unicode::Form;

use crate::declaration::{CHARACTER_ENCODING as NAME, CHARACTER_ENCODING_UNIT};
use crate::direction::Direction;
use crate::{CHUNK, Prepare, PrepareError, PrepareUnit, Stage, Values, filled, overfilled};
use xcore::kept::Kept;

/// Room for a piece three times longer than read, the most UTF-8 a byte of
/// any encoding becomes, and a character over.
const WRITTEN: usize = CHUNK * 3 + 16;

/// Character encoding, as the standard module declares it.
pub const UNIT: PrepareUnit = PrepareUnit::new(CHARACTER_ENCODING_UNIT, open);

/// Where an encoding is written and read.
#[derive(Clone, Copy, Debug)]
enum Named {
    /// The WHATWG standard's, through `codec::charset`.
    Standard(Charset),
    /// A Unicode form, through `codec::unicode`, where the standard does not
    /// write it.
    Form(Form),
}

struct CharacterEncoding {
    named: Named,
    direction: Direction,
    kept: Kept<Pieces>,
}

/// What a step reads and writes text in, kept between Streams.
struct Pieces {
    read: Vec<u8>,
    /// What a piece is written as: [`WRITTEN`] bytes.
    written: Vec<u8>,
}

impl Pieces {
    fn new() -> Self {
        Self {
            read: vec![0u8; CHUNK],
            written: vec![0u8; WRITTEN],
        }
    }
}

// The shape every unit's open has (`node::unit::Open`): its refusal is text.
fn open(stage: Stage, values: &Values) -> Result<Box<dyn Prepare>, String> {
    let label = values.text("encoding");
    let direction = Direction::of(NAME, stage, values, ["decode", "encode"])
        .map_err(|refused| refused.message)?;
    let form = Form::ALL
        .into_iter()
        .find(|form| form.word().eq_ignore_ascii_case(label));
    let named = match (Charset::named(label), form) {
        // UTF-32 is no WHATWG encoding, and UTF-16 is one the standard
        // reads and never writes.
        (_, Some(form @ (Form::Utf32Le | Form::Utf32Be))) => Named::Form(form),
        (_, Some(form @ (Form::Utf16Le | Form::Utf16Be))) if direction == Direction::Outward => {
            Named::Form(form)
        }
        (Some(encoding), _) if encoding.is_single_byte() || encoding.is_written() => {
            Named::Standard(encoding)
        }
        (Some(encoding), _) if direction == Direction::Inward => Named::Standard(encoding),
        (Some(encoding), _) => {
            return Err(format!(
                "{NAME}: '{}' is read, never written",
                encoding.name()
            ));
        }
        (None, _) => {
            return Err(format!("{NAME}: '{label}' names no encoding"));
        }
    };
    Ok(Box::new(CharacterEncoding {
        named,
        direction,
        kept: Kept::new(Pieces::new),
    }))
}

fn refused(why: impl std::fmt::Display) -> PrepareError {
    PrepareError::new(format!("{NAME}: {why}"))
}

impl Prepare for CharacterEncoding {
    fn prepare(
        &self,
        input: &mut (dyn Read + Send),
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        self.kept.with(|pieces| match (self.named, self.direction) {
            (Named::Standard(encoding), Direction::Inward) => {
                decode(encoding, pieces, input, output)
            }
            (Named::Standard(encoding), Direction::Outward) => {
                encode(encoding, pieces, input, output)
            }
            (Named::Form(form), Direction::Inward) => decode_form(form, pieces, input, output),
            (Named::Form(form), Direction::Outward) => encode_form(form, pieces, input, output),
        })
    }
}

fn io(failed: &std::io::Error) -> PrepareError {
    PrepareError::of_io(NAME, failed)
}

fn decode(
    encoding: Charset,
    pieces: &mut Pieces,
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<(), PrepareError> {
    let mut decoder = encoding.decoder();
    let Pieces {
        read: chunk,
        written: text,
    } = pieces;
    // Only ever said in a refusal, so held at the top.
    let mut offset = 0u64;
    loop {
        let read = input.read(chunk).map_err(|failed| io(&failed))?;
        let last = read == 0;
        let mut rest = filled(chunk, read).map_err(|failed| io(&failed))?;
        loop {
            let (result, consumed, written) = decoder.decode(rest, text, last);
            output
                .write_all(filled(text, written).map_err(|failed| io(&failed))?)
                .map_err(|failed| io(&failed))?;
            offset = offset.saturating_add(consumed as u64);
            rest = rest.get(consumed..).ok_or_else(|| io(&overfilled()))?;
            match result {
                Decoded::InputEmpty => break,
                Decoded::OutputFull => {}
                Decoded::Malformed(length) => {
                    return Err(refused(format_args!(
                        "the bytes are not {} near byte {}",
                        encoding.name(),
                        offset.saturating_sub(u64::from(length))
                    )));
                }
            }
        }
        if last {
            return output.flush().map_err(|failed| io(&failed));
        }
    }
}

fn encode(
    encoding: Charset,
    pieces: &mut Pieces,
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<(), PrepareError> {
    let mut encoder = encoding.encoder();
    let Pieces {
        read,
        written: bytes,
    } = pieces;
    let mut utf8 = Utf8Pieces::new(read);
    loop {
        let (mut rest, last) = utf8.next(input)?;
        loop {
            let (result, consumed, written) = encoder.encode(rest, bytes, last);
            output
                .write_all(filled(bytes, written).map_err(|failed| io(&failed))?)
                .map_err(|failed| io(&failed))?;
            rest = rest.get(consumed..).ok_or_else(|| io(&overfilled()))?;
            match result {
                Encoded::InputEmpty => break,
                Encoded::OutputFull => {}
                Encoded::Unmappable(character) => {
                    return Err(refused(format_args!(
                        "{} cannot write U+{:04X}",
                        encoding.name(),
                        u32::from(character)
                    )));
                }
            }
        }
        if last {
            break;
        }
    }
    output.flush().map_err(|failed| io(&failed))
}

fn decode_form(
    form: Form,
    pieces: &mut Pieces,
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<(), PrepareError> {
    // A UTF-32 code unit is four bytes and stands alone, so a piece cut on
    // a multiple of four reads by itself.
    let chunk = &mut pieces.read;
    let mut held = 0usize;
    loop {
        let room = chunk.get_mut(held..).ok_or_else(|| io(&overfilled()))?;
        let read = input.read(room).map_err(|failed| io(&failed))?;
        held = held.checked_add(read).ok_or_else(|| io(&overfilled()))?;
        let piece = filled(chunk, held).map_err(|failed| io(&failed))?;
        let whole = if read == 0 {
            held
        } else {
            (held / 4).saturating_mul(4)
        };
        let text = form
            .decode(piece.get(..whole).unwrap_or(piece))
            .map_err(refused)?;
        output
            .write_all(text.as_bytes())
            .map_err(|failed| io(&failed))?;
        // `whole` is no more than `held`, and `held` no more than the chunk,
        // as `filled` found.
        chunk.copy_within(whole..held, 0);
        held = held.saturating_sub(whole);
        if read == 0 {
            return output.flush().map_err(|failed| io(&failed));
        }
    }
}

fn encode_form(
    form: Form,
    pieces: &mut Pieces,
    input: &mut dyn Read,
    output: &mut dyn Write,
) -> Result<(), PrepareError> {
    let mut utf8 = Utf8Pieces::new(&mut pieces.read);
    loop {
        let (piece, last) = utf8.next(input)?;
        output
            .write_all(&form.encode(piece))
            .map_err(|failed| io(&failed))?;
        if last {
            break;
        }
    }
    output.flush().map_err(|failed| io(&failed))
}

/// UTF-8 read a piece at a time, each piece cut on a whole character, so
/// a character never straddles two, and handed out as a view of the bytes
/// read: the part of a character a piece ends on is moved to the front
/// only when the next piece is read.
struct Utf8Pieces<'a> {
    chunk: &'a mut [u8],
    /// Where the piece last handed out ends.
    handed: usize,
    /// How much of `chunk` was read.
    held: usize,
    offset: u64,
}

impl<'a> Utf8Pieces<'a> {
    /// Read into `chunk`.
    fn new(chunk: &'a mut [u8]) -> Self {
        Self {
            chunk,
            handed: 0,
            held: 0,
            offset: 0,
        }
    }

    /// The next piece, and whether it is the last.
    fn next(&mut self, input: &mut dyn Read) -> Result<(&str, bool), PrepareError> {
        // What was handed out is no more than what was held, and that no
        // more than the chunk, as the last piece found.
        self.chunk.copy_within(self.handed..self.held, 0);
        self.held = self.held.saturating_sub(self.handed);
        self.handed = 0;
        let room = self
            .chunk
            .get_mut(self.held..)
            .ok_or_else(|| io(&overfilled()))?;
        let read = input.read(room).map_err(|failed| io(&failed))?;
        let total = self
            .held
            .checked_add(read)
            .ok_or_else(|| io(&overfilled()))?;
        let last = read == 0;
        let bytes = filled(self.chunk, total).map_err(|failed| io(&failed))?;
        let piece = match str::from_utf8(bytes) {
            Ok(piece) => piece,
            // An incomplete character at the end waits for the next piece;
            // what comes before it is UTF-8, as the error says.
            Err(error) if error.error_len().is_none() && !last => bytes
                .get(..error.valid_up_to())
                .and_then(|valid| str::from_utf8(valid).ok())
                .unwrap_or_default(),
            Err(error) => {
                return Err(refused(format_args!(
                    "the text is not UTF-8 near byte {}",
                    self.offset.saturating_add(error.valid_up_to() as u64)
                )));
            }
        };
        self.held = total;
        self.handed = piece.len();
        // Only ever said in a refusal, so held at the top.
        self.offset = self.offset.saturating_add(piece.len() as u64);
        Ok((piece, last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared;
    use xcore::settings::given;

    fn at(stage: Stage, encoding: &str, input: &[u8]) -> Result<Vec<u8>, PrepareError> {
        prepared(NAME, stage, &[given("encoding", encoding)], input)
    }

    #[test]
    fn a_legacy_encoding_is_read_into_utf8_and_written_back() {
        let latin = b"caf\xE9 \x80";
        let utf8 = at(Stage::Receive, "windows-1252", latin).expect("windows-1252 should read");
        assert_eq!(utf8, "café €".as_bytes());
        assert_eq!(
            at(Stage::Send, "windows-1252", &utf8).expect("windows-1252 should write"),
            latin
        );
        let japanese =
            at(Stage::Send, "shift_jis", "日本".as_bytes()).expect("shift_jis should write");
        assert_eq!(
            at(Stage::Receive, "shift_jis", &japanese).expect("shift_jis should read"),
            "日本".as_bytes()
        );
    }

    #[test]
    fn the_unicode_forms_go_both_ways() {
        for form in ["utf-16le", "utf-16be", "utf-32le", "UTF-32BE"] {
            let written = at(Stage::Send, form, "a€😀".as_bytes()).expect("the form should write");
            assert_eq!(
                at(Stage::Receive, form, &written).expect("the form should read"),
                "a€😀".as_bytes(),
                "{form}"
            );
        }
    }

    #[test]
    fn what_is_not_the_encoding_or_cannot_be_written_is_refused_never_replaced() {
        let refused =
            at(Stage::Receive, "utf-8", b"ok\xFF").expect_err("a byte not UTF-8 should refuse");
        assert!(refused.to_string().contains("near byte 2"), "{refused}");
        let refused = at(Stage::Send, "iso-8859-1", "日".as_bytes())
            .expect_err("a character iso-8859-1 lacks should refuse");
        assert!(refused.to_string().contains("U+65E5"), "{refused}");
        let refused = at(Stage::Send, "utf-8", b"\xC3").expect_err("a cut character should refuse");
        assert!(refused.to_string().contains("not UTF-8"), "{refused}");
        let refused =
            at(Stage::Receive, "klingon", b"").expect_err("an unknown label should refuse");
        assert!(
            refused.to_string().contains("'klingon' names no encoding"),
            "{refused}"
        );
    }

    #[test]
    fn a_character_cut_between_two_pieces_is_read_whole() {
        let mut text_in = "x".repeat(CHUNK - 1);
        text_in.push('€');
        let written =
            at(Stage::Send, "utf-16be", text_in.as_bytes()).expect("utf-16be should write");
        assert_eq!(
            at(Stage::Receive, "utf-16be", &written).expect("utf-16be should read"),
            text_in.as_bytes()
        );
        let latin =
            at(Stage::Send, "windows-1252", text_in.as_bytes()).expect("windows-1252 should write");
        assert_eq!(latin.len(), CHUNK);
    }
}
