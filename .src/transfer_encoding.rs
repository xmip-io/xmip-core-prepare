//! Transfer encoding: bytes spelled as text so a text-only carrier takes
//! them, Base 64 (RFC 4648) above all — decoded on receive, encoded on
//! send, a piece at a time. The spelling is `xmip-core-library-codec`'s,
//! the estate's one; this cuts a Stream into the pieces it spells.

use std::io::{Read, Write};

use crate::declaration::{TRANSFER_ENCODING as NAME, TRANSFER_ENCODING_UNIT};
use crate::direction::Direction;
use crate::{CHUNK, Prepare, PrepareError, PrepareUnit, Stage, Values, filled, overfilled};
use xcore::kept::Kept;

/// Transfer encoding, as the standard module declares it.
pub const UNIT: PrepareUnit = PrepareUnit::new(TRANSFER_ENCODING_UNIT, open);

/// The bytes spelled at a time: whole groups of three, so only the last
/// piece can carry padding.
const GROUPED: usize = CHUNK / 4 * 3;

/// Room for a piece's text: a piece spelled with its line breaks, or what
/// decoding holds over to the next.
const SPELLED: usize = CHUNK + CHUNK / 2;

struct TransferEncoding {
    url: bool,
    line: usize,
    direction: Direction,
    kept: Kept<Pieces>,
}

/// The piece read and the text spelled, kept between Streams.
struct Pieces {
    read: Vec<u8>,
    text: String,
}

impl Pieces {
    fn new() -> Self {
        Self {
            read: vec![0u8; CHUNK],
            text: String::with_capacity(SPELLED),
        }
    }
}

// The shape every unit's open has (`node::unit::Open`): its refusal is text.
fn open(stage: Stage, values: &Values) -> Result<Box<dyn Prepare>, String> {
    Ok(Box::new(TransferEncoding {
        url: values.text("format") == "base64url",
        line: usize::try_from(values.integer("line_length")).unwrap_or(0),
        direction: Direction::of(NAME, stage, values, ["decode", "encode"])
            .map_err(|refused| refused.message)?,
        kept: Kept::new(Pieces::new),
    }))
}

fn refused(why: impl std::fmt::Display) -> PrepareError {
    PrepareError::new(format!("{NAME}: {why}"))
}

impl Prepare for TransferEncoding {
    fn prepare(
        &self,
        input: &mut (dyn Read + Send),
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        self.kept.with(|pieces| match self.direction {
            Direction::Inward => self.decode(pieces, input, output),
            Direction::Outward => self.encode(pieces, input, output),
        })
    }
}

impl TransferEncoding {
    /// Spell the bytes three at a time, so every piece but the last ends
    /// on a whole group and only the last can carry padding.
    fn encode(
        &self,
        pieces: &mut Pieces,
        input: &mut dyn Read,
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        let failed = |failed: std::io::Error| PrepareError::of_io(NAME, &failed);
        let chunk = pieces
            .read
            .get_mut(..GROUPED)
            .ok_or_else(|| failed(overfilled()))?;
        let lines = &mut pieces.text;
        let mut column = 0usize;
        loop {
            let held = fill(input, chunk).map_err(failed)?;
            if held == 0 {
                break;
            }
            let piece = filled(chunk, held).map_err(failed)?;
            let spelled = if self.url {
                codec::base64::encode_url_unpadded(piece)
            } else {
                codec::base64::encode(piece)
            };
            if self.line == 0 {
                output.write_all(spelled.as_bytes()).map_err(failed)?;
            } else {
                // A line at a time: Base 64 is ASCII, so a line is cut
                // anywhere.
                lines.clear();
                let mut rest = spelled.as_str();
                while !rest.is_empty() {
                    if column == self.line {
                        lines.push_str("\r\n");
                        column = 0;
                    }
                    // The column never passes the line's length.
                    let (line, after) =
                        rest.split_at(rest.len().min(self.line.saturating_sub(column)));
                    lines.push_str(line);
                    column = column.saturating_add(line.len());
                    rest = after;
                }
                output.write_all(lines.as_bytes()).map_err(failed)?;
            }
            if held < chunk.len() {
                break;
            }
        }
        output.flush().map_err(failed)
    }

    /// Read the text four characters at a time, line breaks stepped over
    /// as MIME wraps it; anything after the padding is refused.
    fn decode(
        &self,
        pieces: &mut Pieces,
        input: &mut dyn Read,
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        let failed = |failed: std::io::Error| PrepareError::of_io(NAME, &failed);
        let Pieces {
            read: chunk,
            text: digits,
        } = pieces;
        digits.clear();
        let mut padded = false;
        let mut read_so_far = 0u64;
        loop {
            let read = input.read(chunk).map_err(failed)?;
            for &byte in filled(chunk, read).map_err(failed)? {
                if byte == b'\r' || byte == b'\n' {
                    continue;
                }
                if padded && byte != b'=' {
                    return Err(refused(format_args!(
                        "text follows the padding near byte {read_so_far}"
                    )));
                }
                padded |= byte == b'=';
                digits.push(char::from(byte));
            }
            // Only ever said in a refusal, so held at the top.
            read_so_far = read_so_far.saturating_add(read as u64);
            let whole = if read == 0 {
                digits.len()
            } else {
                (digits.len() / 4).saturating_mul(4)
            };
            if whole > 0 && !(padded && read != 0) {
                // A byte past ASCII is a character of two bytes here, and
                // a cut inside one is never Base 64: all that is held is
                // handed to the decoder, which refuses it.
                let held = digits.get(..whole).unwrap_or(digits.as_str());
                let bytes = if self.url {
                    codec::base64::decode_url(held)
                } else {
                    codec::base64::decode(held)
                }
                .map_err(|refusal| refused(format_args!("{refusal} near byte {read_so_far}")))?;
                output.write_all(&bytes).map_err(failed)?;
                digits.drain(..whole);
            }
            if read == 0 {
                break;
            }
        }
        output.flush().map_err(failed)
    }
}

/// Fill `into` from `input` as far as it goes: short only at the end.
fn fill(input: &mut dyn Read, into: &mut [u8]) -> std::io::Result<usize> {
    let mut held = 0usize;
    loop {
        let room = into.get_mut(held..).ok_or_else(overfilled)?;
        if room.is_empty() {
            return Ok(held);
        }
        match input.read(room)? {
            0 => return Ok(held),
            read => held = held.checked_add(read).ok_or_else(overfilled)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared;
    use xcore::settings::{Given, given};

    fn encoded(given: &[(String, Given)], bytes: &[u8]) -> Vec<u8> {
        prepared(NAME, Stage::Send, given, bytes).expect("the bytes should encode")
    }

    fn decoded(given: &[(String, Given)], text: &[u8]) -> Vec<u8> {
        prepared(NAME, Stage::Receive, given, text).expect("the text should decode")
    }

    #[test]
    fn bytes_are_encoded_on_send_and_decoded_on_receive() {
        let bytes = Vec::from_fn(256, |at| {
            u8::try_from(at).expect("a byte should be under 256")
        });
        let encoded = encoded(&[], &bytes);
        assert_eq!(encoded, codec::base64::encode(&bytes).as_bytes());
        assert_eq!(decoded(&[], &encoded), bytes);
    }

    #[test]
    fn lines_are_wrapped_and_read_back_over_their_breaks() {
        let bytes = vec![0xA5u8; 200];
        let given = [("line_length".to_string(), Given::Integer(76))];
        let encoded = encoded(&given, &bytes);
        let text_lines: Vec<&[u8]> = encoded.split(|byte| *byte == b'\n').collect();
        assert!(
            text_lines.iter().all(|line| line.len() <= 77),
            "{text_lines:?}"
        );
        assert_eq!(
            text_lines.iter().map(|line| line.len()).collect::<Vec<_>>(),
            [77, 77, 77, 40]
        );
        assert_eq!(decoded(&given, &encoded), bytes);
    }

    #[test]
    fn the_url_alphabet_is_written_without_padding() {
        let given = [given("format", "base64url")];
        assert_eq!(encoded(&given, b"\xFB\xFF"), b"-_8");
        assert_eq!(decoded(&given, b"-_8"), b"\xFB\xFF");
    }

    #[test]
    fn text_after_the_padding_and_a_foreign_character_are_refused() {
        let refused = prepared(NAME, Stage::Receive, &[], b"QQ==QQ==")
            .expect_err("text after the padding should refuse");
        assert!(
            refused.to_string().contains("follows the padding"),
            "{refused}"
        );
        let refused = prepared(NAME, Stage::Receive, &[], b"QQ*=")
            .expect_err("a character outside the alphabet should refuse");
        assert!(
            refused.to_string().starts_with("TransferEncoding:"),
            "{refused}"
        );
    }

    #[test]
    fn a_byte_past_ascii_is_refused_wherever_a_piece_is_cut() {
        for text in [&b"QQQ\xC3"[..], b"Q\xC3QQ", b"QQQQ\xC3QQ"] {
            let refused = prepared(NAME, Stage::Receive, &[], text)
                .expect_err("a byte past ASCII should refuse");
            assert!(
                refused
                    .to_string()
                    .starts_with("TransferEncoding: not base 64"),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_stream_longer_than_a_piece_is_spelled_as_one() {
        let bytes = Vec::from_fn(CHUNK * 3 + 7, |at| {
            u8::try_from(at % 253).expect("a remainder of 253 should be a byte")
        });
        let encoded = encoded(&[], &bytes);
        assert_eq!(encoded, codec::base64::encode(&bytes).as_bytes());
        assert_eq!(decoded(&[], &encoded), bytes);
    }
}
