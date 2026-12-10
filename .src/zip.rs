//! One entry of a zip archive (PKWARE's APPNOTE), read and written as a
//! stream: read from its local header without the central directory,
//! which lies at the end, and written with its sizes after its data, so
//! neither direction holds the archive or seeks in it.
//!
//! Stored and deflated entries are read; an entry is written deflated.
//! An archive is one Stream's container, so an entry is one Stream: the
//! one named, or the first. Reading every entry as a Stream of its own is
//! debatching, not Preparation. A stored entry whose size is said only
//! after its data cannot be read as a stream and is refused, as is
//! writing an entry over 4 GiB, which needs zip64's records.

use std::io::{self, BufRead, Read, Write};

use flate2::{Compress, Decompress};

use crate::deflate::{Checked, CrcReader, deflate, inflate};
use crate::limit::Tally;
use crate::{PrepareError, copy};

const LOCAL: u32 = 0x0403_4b50;
const CENTRAL: u32 = 0x0201_4b50;
const DESCRIPTOR: u32 = 0x0807_4b50;
const END: u32 = 0x0605_4b50;
/// Sizes and the check said after the data (APPNOTE 4.4.4, bit 3).
const SIZES_AFTER: u16 = 1 << 3;
/// The name is UTF-8 (APPNOTE 4.4.4, bit 11).
const UTF8_NAME: u16 = 1 << 11;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;
/// 1980-01-01, the first date the archive's clock has.
const FIRST_DATE: u16 = (1 << 5) | 1;
/// APPNOTE 4.4.3: version 2.0 reads deflate and the data descriptor.
const VERSION: u16 = 20;
/// The zip64 extended information's header ID (APPNOTE 4.5.2).
const ZIP64: u16 = 0x0001;
/// A local file header's bytes besides its name (APPNOTE 4.3.7).
const LOCAL_FIXED: usize = 30;
/// The bytes written after an entry's data besides its name: the data
/// descriptor's, the central directory record's and its end's.
const TRAILER_FIXED: usize = 16 + 46 + 22;

const NAME: &str = crate::declaration::COMPRESSION;

fn refused(why: impl std::fmt::Display) -> PrepareError {
    PrepareError::new(format!("{NAME}: {why}"))
}

/// A local file header, as far as reading its entry needs.
struct Local {
    flags: u16,
    method: u16,
    crc: u32,
    compressed: u64,
    name: String,
    zip64: bool,
}

/// Write the entry `wanted` names, or the first, from the archive `input`
/// to `output`, its check verified, a deflated entry inflated by
/// `decompress` through `written`. Every deflated entry is counted against
/// `tally`, the ones passed over too: what they inflate to is work done.
///
/// # Errors
/// The archive ends before such an entry, an entry is neither stored nor
/// deflated, its data does not match its check, the entries inflate past
/// `tally`'s limit, or it cannot be read.
pub(crate) fn read_entry(
    input: &mut dyn BufRead,
    wanted: Option<&str>,
    (decompress, written, tally): (&mut Decompress, &mut [u8], &Tally),
    output: &mut dyn Write,
) -> Result<u64, PrepareError> {
    let mut input = input;
    loop {
        let signature = u32_le(&mut input)?;
        if signature != LOCAL {
            return Err(match wanted {
                Some(name) => refused(format_args!("the archive holds no entry named '{name}'")),
                None => refused("the archive holds no entry"),
            });
        }
        let local = local_header(&mut input)?;
        let chosen = wanted.is_none_or(|name| name == local.name);
        let mut checked = Checked::new(if chosen { Some(&mut *output) } else { None });
        let written = match local.method {
            STORED if local.flags & SIZES_AFTER != 0 => {
                return Err(refused(format_args!(
                    "the stored entry '{}' says its size only after its data",
                    local.name
                )));
            }
            STORED => copy(NAME, &mut (&mut input).take(local.compressed), &mut checked)?,
            DEFLATED => inflate(
                decompress,
                false,
                (written, tally),
                &mut *input,
                &mut checked,
            )
            .map_err(|failed| PrepareError::of_io(NAME, &failed))?,
            other => {
                return Err(refused(format_args!(
                    "the entry '{}' is compressed by method {other}, neither stored nor deflated",
                    local.name
                )));
            }
        };
        let expected = if local.flags & SIZES_AFTER == 0 {
            local.crc
        } else {
            descriptor(&mut input, local.zip64)?
        };
        if chosen {
            if checked.crc.sum() != expected {
                return Err(refused(format_args!(
                    "the entry '{}' does not match its check",
                    local.name
                )));
            }
            return Ok(written);
        }
    }
}

/// The local file header after its signature, field by field as APPNOTE
/// 4.3.7 lays it out, little-endian.
fn local_header(input: &mut impl Read) -> Result<Local, PrepareError> {
    let _needed = u16_le(input)?;
    let flags = u16_le(input)?;
    let method = u16_le(input)?;
    let _time_and_date = u32_le(input)?;
    let crc = u32_le(input)?;
    let stated = u64::from(u32_le(input)?);
    let original = u32_le(input)?;
    let mut name = vec![0u8; usize::from(u16_le(input)?)];
    let mut extra = vec![0u8; usize::from(u16_le(input)?)];
    read_exact(input, &mut name)?;
    read_exact(input, &mut extra)?;
    let zip64 = zip64_size(&extra, original, stated);
    Ok(Local {
        flags,
        method,
        crc,
        compressed: zip64.unwrap_or(stated),
        name: String::from_utf8_lossy_owned(name),
        zip64: zip64.is_some(),
    })
}

/// The compressed size the zip64 extended information gives, where the
/// header carries one (APPNOTE 4.5.3: the original size first, where its
/// field is full, then the compressed size).
fn zip64_size(extra: &[u8], original: u32, compressed: u64) -> Option<u64> {
    let mut rest = extra;
    while let Some(([i0, i1, s0, s1], after)) = rest.split_first_chunk::<4>() {
        let (body, next) = after.split_at_checked(usize::from(u16::from_le_bytes([*s0, *s1])))?;
        if u16::from_le_bytes([*i0, *i1]) == ZIP64 {
            let skip = if original == u32::MAX { 8 } else { 0 };
            let field = body.get(skip..).and_then(<[u8]>::first_chunk::<8>);
            return Some(match (compressed == u64::from(u32::MAX), field) {
                (true, Some(field)) => u64::from_le_bytes(*field),
                _ => compressed,
            });
        }
        rest = next;
    }
    None
}

/// The check a data descriptor gives, its signature optional and its sizes
/// eight bytes wide after a zip64 header (APPNOTE 4.3.9).
fn descriptor(input: &mut impl Read, zip64: bool) -> Result<u32, PrepareError> {
    let first = u32_le(input)?;
    let crc = if first == DESCRIPTOR {
        u32_le(input)?
    } else {
        first
    };
    // The sizes, read past: the check is what verifies the entry.
    if zip64 {
        read_exact(input, &mut [0u8; 16])?;
    } else {
        read_exact(input, &mut [0u8; 8])?;
    }
    Ok(crc)
}

/// Write `input` to `output` as an archive of one entry called `name`,
/// deflated by `compress`, read through `read` and written through
/// `written`.
///
/// # Errors
/// The entry is over 4 GiB, or reading or writing failed.
pub(crate) fn write_entry(
    input: &mut dyn Read,
    name: &str,
    (compress, read, written): (&mut Compress, &mut [u8], &mut [u8]),
    output: &mut dyn Write,
) -> Result<(), PrepareError> {
    let mut counted = Counted {
        inner: output,
        written: 0,
    };
    let flags = SIZES_AFTER | UTF8_NAME;
    let mut header = Vec::with_capacity(name.len().saturating_add(LOCAL_FIXED));
    put32(&mut header, LOCAL);
    for field in [VERSION, flags, DEFLATED, 0, FIRST_DATE] {
        put16(&mut header, field);
    }
    header.extend_from_slice(&[0; 12]);
    put16(&mut header, name_length(name)?);
    put16(&mut header, 0);
    header.extend_from_slice(name.as_bytes());
    write_all(&mut counted, &header)?;

    let mut reading = CrcReader::new(input);
    let before = counted.written;
    deflate(compress, read, written, &mut reading, &mut counted)
        .map_err(|failed| PrepareError::of_io(NAME, &failed))?;
    let (crc, original) = (reading.crc, reading.read);
    // The count only grows, so what came after `before` is the difference.
    let compressed = counted.written.saturating_sub(before);
    let (compressed, original) = match (u32::try_from(compressed), u32::try_from(original)) {
        (Ok(compressed), Ok(original)) if original != u32::MAX && compressed != u32::MAX => {
            (compressed, original)
        }
        _ => {
            return Err(refused(
                "an entry over 4 GiB is not written; name gzip or zstd",
            ));
        }
    };

    let mut trailer = Vec::with_capacity(name.len().saturating_add(TRAILER_FIXED));
    for field in [DESCRIPTOR, crc.sum(), compressed, original] {
        put32(&mut trailer, field);
    }
    let central_start = trailer.len();
    let central_at = counted.written.saturating_add(central_start as u64);
    put32(&mut trailer, CENTRAL);
    for field in [VERSION, VERSION, flags, DEFLATED, 0, FIRST_DATE] {
        put16(&mut trailer, field);
    }
    for field in [crc.sum(), compressed, original] {
        put32(&mut trailer, field);
    }
    put16(&mut trailer, name_length(name)?);
    trailer.extend_from_slice(&[0; 12]);
    put32(&mut trailer, 0);
    trailer.extend_from_slice(name.as_bytes());
    let central_size = trailer.len().saturating_sub(central_start) as u64;
    put32(&mut trailer, END);
    for field in [0, 0, 1, 1] {
        put16(&mut trailer, field);
    }
    for field in [central_size, central_at] {
        put32(&mut trailer, offset32(field)?);
    }
    put16(&mut trailer, 0);
    write_all(&mut counted, &trailer)
}

#[expect(
    clippy::map_err_ignore,
    reason = "a TryFromIntError says only that the value does not fit, which the refusal says"
)]
fn offset32(offset: u64) -> Result<u32, PrepareError> {
    u32::try_from(offset).map_err(|_| refused("the archive is over 4 GiB"))
}

#[expect(
    clippy::map_err_ignore,
    reason = "a TryFromIntError says only that the value does not fit, which the refusal says"
)]
fn name_length(name: &str) -> Result<u16, PrepareError> {
    u16::try_from(name.len()).map_err(|_| refused("an entry's name is over 65535 bytes"))
}

fn put16(into: &mut Vec<u8>, value: u16) {
    into.extend_from_slice(&value.to_le_bytes());
}

fn put32(into: &mut Vec<u8>, value: u32) {
    into.extend_from_slice(&value.to_le_bytes());
}

fn u16_le(input: &mut impl Read) -> Result<u16, PrepareError> {
    let mut bytes = [0u8; 2];
    read_exact(input, &mut bytes)?;
    Ok(u16::from_le_bytes(bytes))
}

fn u32_le(input: &mut impl Read) -> Result<u32, PrepareError> {
    let mut bytes = [0u8; 4];
    read_exact(input, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_exact(input: &mut impl Read, into: &mut [u8]) -> Result<(), PrepareError> {
    input
        .read_exact(into)
        .map_err(|failed| match failed.kind() {
            io::ErrorKind::UnexpectedEof => refused("the archive ends inside an entry"),
            _ => PrepareError::of_io(NAME, &failed),
        })
}

fn write_all(output: &mut impl Write, bytes: &[u8]) -> Result<(), PrepareError> {
    output
        .write_all(bytes)
        .map_err(|failed| PrepareError::of_io(NAME, &failed))
}

/// The bytes written, counted.
struct Counted<'a> {
    inner: &'a mut dyn Write,
    written: u64,
}

impl Write for Counted<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        // Held at the top, which no archive comes near: one over 4 GiB is
        // refused.
        self.written = self.written.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_zip64_size_is_read_past_other_fields_and_only_where_it_is_whole() {
        let mut extra = vec![0x99, 0x99, 2, 0, 0xaa, 0xbb];
        extra.extend_from_slice(&ZIP64.to_le_bytes());
        extra.extend_from_slice(&16u16.to_le_bytes());
        extra.extend_from_slice(&7u64.to_le_bytes());
        extra.extend_from_slice(&(5u64 << 32).to_le_bytes());
        let full = u64::from(u32::MAX);
        assert_eq!(zip64_size(&extra, u32::MAX, full), Some(5 << 32));
        assert_eq!(zip64_size(&extra, 3, full), Some(7), "no original first");
        assert_eq!(
            zip64_size(&extra, u32::MAX, 9),
            Some(9),
            "a size of its own"
        );
        assert_eq!(zip64_size(&extra[..6], u32::MAX, full), None, "none there");
        assert_eq!(zip64_size(&extra[..12], u32::MAX, full), None, "cut short");
        let mut short = extra[..10].to_vec();
        short.extend_from_slice(&7u64.to_le_bytes());
        short[8] = 8;
        assert_eq!(zip64_size(&short, u32::MAX, full), Some(full), "no room");
    }
}
