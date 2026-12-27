//! Compression: on receive a compressed Stream is decompressed, on send a
//! Stream is compressed, each a piece at a time. The format is a setting,
//! never the unit's name (the owner, 2026-10-21).
//!
//! gzip, zlib, raw deflate and a zip entry are deflate (`crate::deflate`),
//! over `flate2`'s pure-Rust backend, each in its own frame: zlib's the
//! compressor's, gzip's `crate::gzip`, a zip archive's `crate::zip`, one
//! entry being one Stream. zstd is `ruzstd`'s, Rust throughout, where the
//! `zstd` crate binds the C library.
//!
//! A step keeps its compressor or decoder between Streams (`crate::kept`),
//! all but zstd's compressor, which `ruzstd` makes for every Stream and
//! gives no way to keep.
//!
//! Decompressing is held to the step's `ceiling` and `ratio`
//! (`crate::limit`), every format alike, so a compression bomb is refused
//! while it is read.

use std::io::{Read, Write};

use flate2::{Compress, Compression as Level, Decompress};
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

use crate::declaration::{COMPRESSION as NAME, COMPRESSION_UNIT};
use crate::deflate::{deflate, inflate};
use crate::direction::Direction;
use crate::limit::{Bounded, Compressed, Limit, Tally};
use crate::whole::Whole;
use crate::{CHUNK, Prepare, PrepareError, PrepareUnit, Stage, Values, copy, gzip, zip};
use xcore::kept::Kept;
use xcore::kept::Reading;

/// Compression, as the standard module declares it.
pub const UNIT: PrepareUnit = PrepareUnit::new(COMPRESSION_UNIT, open);

/// A compression format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Gzip,
    Zlib,
    Deflate,
    Zstd,
    Zip,
}

/// Compression opened for one step.
struct Compression {
    format: Format,
    level: Level,
    entry: Option<String>,
    /// How much decompressing may make of one Stream.
    limit: Limit,
    /// Its coder, the one its format and direction need.
    kept: Kept<Working>,
}

/// What a step compresses or decompresses with, kept between Streams.
struct Working {
    read: Vec<u8>,
    written: Vec<u8>,
    coder: Coder,
}

/// The one coder a step's format and direction need.
enum Coder {
    Deflate(Compress),
    Inflate(Decompress),
    Frames(Box<FrameDecoder>),
    /// zstd's compressor, made by `ruzstd` for every Stream.
    Made,
}

impl Working {
    fn new(format: Format, level: Level, direction: Direction) -> Self {
        let zlib = format == Format::Zlib;
        let coder = match (format, direction) {
            (Format::Zstd, Direction::Inward) => Coder::Frames(Box::new(FrameDecoder::new())),
            (Format::Zstd, Direction::Outward) => Coder::Made,
            (_, Direction::Inward) => Coder::Inflate(Decompress::new(zlib)),
            (_, Direction::Outward) => Coder::Deflate(Compress::new(level, zlib)),
        };
        Self {
            read: vec![0u8; CHUNK],
            written: vec![0u8; CHUNK],
            coder,
        }
    }
}

// The shape every unit's open has (`node::unit::Open`): its refusal is text.
fn open(stage: Stage, values: &Values) -> Result<Box<dyn Prepare>, String> {
    let format = match values.text("format") {
        "gzip" => Format::Gzip,
        "zlib" => Format::Zlib,
        "deflate" => Format::Deflate,
        "zstd" => Format::Zstd,
        _ => Format::Zip,
    };
    let level = match values.text("level") {
        "fastest" => Level::fast(),
        "best" => Level::best(),
        _ => Level::default(),
    };
    let direction = Direction::of(NAME, stage, values, ["decompress", "compress"])
        .map_err(|refused| refused.message)?;
    Ok(Box::new(Compression {
        format,
        level,
        entry: values.optional_text("entry").map(str::to_string),
        limit: Limit::of(values),
        kept: Kept::new(move || Working::new(format, level, direction)),
    }))
}

impl Prepare for Compression {
    fn prepare(
        &self,
        input: &mut (dyn Read + Send),
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        self.kept.with(|working| match &mut working.coder {
            Coder::Deflate(compress) => self.deflate(
                compress,
                (&mut working.read, &mut working.written),
                input,
                output,
            ),
            Coder::Inflate(decompress) => self.inflate(
                decompress,
                (&mut working.read, &mut working.written),
                input,
                output,
            ),
            Coder::Frames(frames) => {
                let tally = Tally::new(self.limit);
                let mut compressed = Compressed {
                    inner: input,
                    tally: &tally,
                };
                let mut reading = Reading::new(&mut compressed, &mut working.read);
                let mut decoder =
                    StreamingDecoder::new_with_decoder(&mut reading, &mut **frames)
                        .map_err(|refused| PrepareError::new(format!("{NAME}: {refused}")))?;
                let mut bounded = Bounded {
                    inner: output,
                    tally: &tally,
                };
                copy(NAME, &mut decoder, &mut bounded)?;
                output
                    .flush()
                    .map_err(|failed| PrepareError::of_io(NAME, &failed))
            }
            // ruzstd compresses at its fastest level alone; its others are
            // declared and not implemented, and panic. The declaration says
            // so of `level`.
            Coder::Made => {
                let (mut read, mut written) = (Whole::over(input), Whole::over(&mut *output));
                ruzstd::encoding::compress(
                    &mut read,
                    &mut written,
                    ruzstd::encoding::CompressionLevel::Fastest,
                );
                read.whole()
                    .and_then(|()| written.whole())
                    .map_err(|failed| PrepareError::of_io(NAME, &failed))?;
                output
                    .flush()
                    .map_err(|failed| PrepareError::of_io(NAME, &failed))
            }
        })
    }
}

impl Compression {
    fn deflate(
        &self,
        compress: &mut Compress,
        (read, written): (&mut [u8], &mut [u8]),
        input: &mut dyn Read,
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        let failed = |failed: std::io::Error| PrepareError::of_io(NAME, &failed);
        match self.format {
            Format::Gzip => {
                gzip::write_member(compress, self.level, (read, written), input, output)
            }
            Format::Zip => zip::write_entry(
                input,
                self.entry.as_deref().unwrap_or("content"),
                (compress, read, written),
                output,
            ),
            _ => deflate(compress, read, written, input, output)
                .and_then(|()| output.flush())
                .map_err(failed),
        }
    }

    fn inflate(
        &self,
        decompress: &mut Decompress,
        (read, written): (&mut [u8], &mut [u8]),
        input: &mut dyn Read,
        output: &mut dyn Write,
    ) -> Result<(), PrepareError> {
        let failed = |failed: std::io::Error| PrepareError::of_io(NAME, &failed);
        let mut reading = Reading::new(input, read);
        let tally = Tally::new(self.limit);
        match self.format {
            // A gzip Stream may hold several members end to end (RFC 1952
            // section 2.2), read as one.
            Format::Gzip => gzip::read_members(decompress, (written, &tally), &mut reading, output),
            Format::Zip => zip::read_entry(
                &mut reading,
                self.entry.as_deref(),
                (decompress, written, &tally),
                output,
            )
            .map(|_| ()),
            zlib_or_deflate => inflate(
                decompress,
                zlib_or_deflate == Format::Zlib,
                (written, &tally),
                &mut reading,
                output,
            )
            .and_then(|_| output.flush())
            .map_err(failed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared;

    /// A Stream that fails once `left` bytes went through it.
    struct Failing {
        left: usize,
    }

    impl Failing {
        fn takes(&mut self, asked: usize) -> std::io::Result<usize> {
            let taken = asked.min(self.left);
            self.left -= taken;
            if taken == 0 {
                return Err(std::io::Error::other("the far end went"));
            }
            Ok(taken)
        }
    }

    impl Read for Failing {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            self.takes(into.len())
        }
    }

    impl Write for Failing {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.takes(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_stream_that_fails_is_refused_and_never_a_panic() {
        for format in crate::declaration::COMPRESSION_FORMATS {
            for left in [0, 1, 300_000] {
                let unit = crate::open(NAME, Stage::Send, &[given("format", *format)])
                    .expect("the unit should open");
                let refused = unit
                    .prepare(&mut Failing { left }, &mut Vec::new())
                    .expect_err("a Stream cut short should refuse");
                assert!(
                    refused.to_string().contains("the far end went"),
                    "{format}, read, {left}: {refused}"
                );
            }
            let unit = crate::open(NAME, Stage::Send, &[given("format", *format)])
                .expect("the unit should open");
            let refused = unit
                .prepare(&mut &TEXT[..], &mut Failing { left: 1 })
                .expect_err("an output that fails should refuse");
            assert!(
                refused.to_string().contains("the far end went"),
                "{format}, written: {refused}"
            );
        }
    }
    use xcore::settings::{Given, given};

    const TEXT: &[u8] = b"<Order><Line>one</Line><Line>two</Line></Order>\n";

    /// `input` compressed as `format`.
    fn compressed(format: &str, input: &[u8]) -> Vec<u8> {
        prepared(NAME, Stage::Send, &[given("format", format)], input)
            .expect("the text should compress")
    }

    fn both_ways(format: &str) {
        let given = [given("format", format)];
        let compressed = compressed(format, TEXT);
        assert_ne!(compressed, TEXT, "{format}");
        let back = prepared(NAME, Stage::Receive, &given, &compressed)
            .expect("what was compressed should decompress");
        assert_eq!(back, TEXT, "{format}");
    }

    #[test]
    fn every_format_compresses_on_send_and_decompresses_on_receive() {
        for format in crate::declaration::COMPRESSION_FORMATS {
            both_ways(format);
        }
    }

    #[test]
    fn process_preparation_names_its_direction() {
        let refused = prepared(NAME, Stage::Process, &[], TEXT)
            .expect_err("process preparation should need a direction");
        assert!(
            refused.to_string().contains("'decompress' or 'compress'"),
            "{refused}"
        );
        let compressed = prepared(
            NAME,
            Stage::Process,
            &[given("direction", "compress"), given("level", "best")],
            TEXT,
        )
        .expect("the text should compress");
        let back = prepared(
            NAME,
            Stage::Process,
            &[given("direction", "decompress")],
            &compressed,
        )
        .expect("what was compressed should decompress");
        assert_eq!(back, TEXT);
    }

    #[test]
    fn what_is_not_compressed_as_named_is_refused_in_words() {
        for format in crate::declaration::COMPRESSION_FORMATS {
            let refused = prepared(NAME, Stage::Receive, &[given("format", *format)], TEXT)
                .expect_err("text that is not compressed should refuse");
            assert!(
                refused.to_string().starts_with("Compression:"),
                "{format}: {refused}"
            );
        }
    }

    /// `input` decompressed as `format` with `besides` given too: the
    /// verdict, and how many bytes reached the output before it.
    fn inflated(format: &str, besides: &[(String, Given)], input: &[u8]) -> (String, usize) {
        let mut settings = vec![given("format", format)];
        settings.extend_from_slice(besides);
        let unit = crate::open(NAME, Stage::Receive, &settings).expect("the unit should open");
        let mut output = Vec::new();
        let verdict = unit.prepare(&mut &input[..], &mut output);
        (
            verdict.err().map_or_default(|e| e.to_string()),
            output.len(),
        )
    }

    #[test]
    fn a_compression_bomb_is_refused_at_the_ratio_before_it_is_out() {
        let zeros = vec![0u8; 8 << 20];
        for format in crate::declaration::COMPRESSION_FORMATS {
            let bomb = compressed(format, &zeros);
            let (refused, out) = inflated(format, &[], &bomb);
            assert!(refused.contains("to 1"), "{format}: {refused}");
            assert!(
                out <= (1 << 20) + 2 * CHUNK,
                "{format}: {out} bytes out first"
            );
            let wide = [("ratio".to_string(), Given::Integer(1_000_000))];
            assert_eq!(inflated(format, &wide, &bomb), (String::new(), zeros.len()));
        }
    }

    #[test]
    fn the_output_ceiling_is_a_step_s_to_set() {
        for format in crate::declaration::COMPRESSION_FORMATS {
            let compressed = compressed(format, TEXT);
            let low = [("ceiling".to_string(), Given::Integer(16))];
            let (refused, out) = inflated(format, &low, &compressed);
            assert!(
                refused.ends_with("bytes is over the 16 bytes this step decompresses"),
                "{format}: {refused}"
            );
            assert!(out <= 16, "{format}: {out}");
            assert_eq!(
                inflated(format, &[], &compressed),
                (String::new(), TEXT.len())
            );
        }
    }

    #[test]
    fn a_gzip_name_with_no_end_is_refused_at_64_kib() {
        let mut header = vec![0x1f, 0x8b, 8, 1 << 3, 0, 0, 0, 0, 0, 255];
        header.extend(vec![b'n'; 1 << 20]);
        let (refused, _) = inflated("gzip", &[], &header);
        assert!(refused.contains("runs past 64 KiB"), "{refused}");
    }

    #[test]
    fn a_gzip_name_is_read_past_up_to_64_kib_with_its_end() {
        let member = compressed("gzip", TEXT);
        let named = |name: &[u8]| {
            let mut named = member[..10].to_vec();
            named[3] = 1 << 3;
            named.extend_from_slice(name);
            named.extend_from_slice(&member[10..]);
            inflated("gzip", &[], &named)
        };
        assert_eq!(named(b"order.xml\0"), (String::new(), TEXT.len()));
        let mut longest = vec![b'n'; (64 << 10) - 1];
        longest.push(0);
        assert_eq!(named(&longest), (String::new(), TEXT.len()));
        let (refused, _) = inflated(
            "gzip",
            &[],
            &[0x1f, 0x8b, 8, 1 << 3, 0, 0, 0, 0, 0, 255, b'n'],
        );
        assert!(refused.ends_with("ends inside a member"), "{refused}");
    }

    #[test]
    fn a_gzip_stream_of_two_members_reads_as_one() {
        let given = [given("format", "gzip")];
        let mut two = compressed("gzip", b"one ");
        two.extend(compressed("gzip", b"two"));
        let back =
            prepared(NAME, Stage::Receive, &given, &two).expect("both members should decompress");
        assert_eq!(back, b"one two");
    }
}
