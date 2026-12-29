//! Character encoding: text in the far end's encoding read into UTF-8 on
//! receive, and UTF-8 written in the far end's on send, a piece at a time.
//! Strict both ways (ADR-0038, amendment 2026-09-26): bytes that are not
//! the named encoding, and a character the named encoding cannot write,
//! are refused, never replaced, because a replacement character is a
//! payload silently changed.
//!
//! A Location's own `encoding` says the same without a step, and the Stream
//! is then translated only when something reads it (ADR-0038, amendment
//! 2026-12-29); this unit is for the text inside what another step undoes
//! or makes, and says it where the order of the steps does. Both are the
//! estate's one translation, `codec::encoding`, by any of the WHATWG
//! standard's labels (`windows-1252`, `iso-8859-1`, `shift_jis`, …) or a
//! Unicode form's word; an XML declaration is written naming the encoding
//! written. A byte order mark is carried over as U+FEFF, for Text
//! Normalization to keep or remove.

use std::io::{self, Read, Write};

use codec::encoding::{Encoding, Translator};
use xcore::kept::Kept;

use crate::declaration::{CHARACTER_ENCODING as NAME, CHARACTER_ENCODING_UNIT};
use crate::direction::Direction;
use crate::{Prepare, PrepareError, PrepareUnit, Stage, Values};

/// Character encoding, as the standard module declares it.
pub const UNIT: PrepareUnit = PrepareUnit::new(CHARACTER_ENCODING_UNIT, open);

/// What a step translates with, kept between Streams.
struct CharacterEncoding(Kept<Translator>);

// The shape every unit's open has (`node::unit::Open`): its refusal is text.
fn open(stage: Stage, values: &Values) -> Result<Box<dyn Prepare>, String> {
    let direction = Direction::of(NAME, stage, values, ["decode", "encode"])
        .map_err(|refused| refused.message)?;
    let named = Encoding::named(values.text("encoding")).map_err(|why| format!("{NAME}: {why}"))?;
    let (from, to) = match direction {
        Direction::Inward => (named, Encoding::UTF_8),
        Direction::Outward => (Encoding::UTF_8, named),
    };
    Ok(Box::new(CharacterEncoding(Kept::new(move || {
        Translator::new(from, to).carrying_mark()
    }))))
}

impl Prepare for CharacterEncoding {
    fn prepare(
        &self,
        input: &mut (dyn Read + Send),
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        self.0
            .with(|translator| translator.translate(input, output))
            .map_err(|failed: io::Error| PrepareError::of_io(NAME, &failed))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CHUNK, prepared};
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
