//! A Stream handed to a library that panics where a read or a write fails:
//! the failure is kept here, the library told the Stream ended or its bytes
//! were taken, and its caller asks [`Whole::whole`] once it returns. So a
//! Stream cut short is a refusal the node records, and nothing is held whole
//! to get there. `ruzstd` 0.9 unwraps every read and write its compressor
//! makes, and a node panicked with it until 2026-12-27 (open problem 573).

use std::io::{ErrorKind, Read, Result, Write};

/// `inner`, whose first failure is kept rather than answered.
pub(crate) struct Whole<T> {
    inner: T,
    failed: Option<std::io::Error>,
}

impl<T> Whole<T> {
    pub(crate) const fn over(inner: T) -> Self {
        Self {
            inner,
            failed: None,
        }
    }

    /// Whether everything asked of it was done.
    ///
    /// # Errors
    ///
    /// Its first failure.
    pub(crate) fn whole(self) -> Result<()> {
        self.failed.map_or(Ok(()), Err)
    }
}

impl<T: Read> Read for Whole<T> {
    /// What the Stream holds next, or nothing once it failed.
    fn read(&mut self, into: &mut [u8]) -> Result<usize> {
        while self.failed.is_none() {
            match self.inner.read(into) {
                Ok(read) => return Ok(read),
                Err(again) if again.kind() == ErrorKind::Interrupted => {}
                Err(failed) => self.failed = Some(failed),
            }
        }
        Ok(0)
    }
}

impl<T: Write> Write for Whole<T> {
    /// Every byte taken: written, or let go of once it failed.
    fn write(&mut self, bytes: &[u8]) -> Result<usize> {
        if self.failed.is_none() {
            self.failed = self.inner.write_all(bytes).err();
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> Result<()> {
        if self.failed.is_none() {
            self.failed = self.inner.flush().err();
        }
        Ok(())
    }
}
