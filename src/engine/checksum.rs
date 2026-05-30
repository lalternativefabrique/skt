//! Streaming sha256 with constant-time verification.

use std::io::{self, Read, Write};

use sha2::{Digest, Sha256};

use crate::engine::EngineError;

/// A writer that feeds everything written through it into a Sha256 digest
/// while forwarding the bytes to an inner sink. Lets us hash a download in
/// one pass as it streams to disk.
pub struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> HashingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// Consume the writer, returning the lowercase hex digest.
    pub fn finalize_hex(self) -> String {
        hex(&self.hasher.finalize())
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Stream `reader` into `writer`, returning the sha256 hex of the bytes.
pub fn copy_hashed<R: Read, W: Write>(mut reader: R, writer: W) -> Result<String, EngineError> {
    let mut hw = HashingWriter::new(writer);
    io::copy(&mut reader, &mut hw).map_err(EngineError::Io)?;
    hw.flush().map_err(EngineError::Io)?;
    Ok(hw.finalize_hex())
}

/// Compare two hex digests in constant time. Returns a clear mismatch
/// error so a corrupt download never looks like a network blip.
pub fn verify(expected: &str, actual: &str) -> Result<(), EngineError> {
    if constant_time_eq(expected.as_bytes(), actual.as_bytes()) {
        Ok(())
    } else {
        Err(EngineError::ChecksumMismatch {
            expected: expected.to_string(),
            actual: actual.to_string(),
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0xf) as u32, 16).unwrap());
    }
    s
}

/// Length-then-byte constant-time equality (no early exit on content).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_has_known_digest() {
        let digest = copy_hashed(&b""[..], Vec::new()).unwrap();
        assert_eq!(
            digest,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hashes_and_forwards_bytes() {
        let mut sink = Vec::new();
        let digest = copy_hashed(&b"abc"[..], &mut sink).unwrap();
        assert_eq!(sink, b"abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_matches() {
        assert!(verify("deadbeef", "deadbeef").is_ok());
    }

    #[test]
    fn verify_mismatch_errors() {
        let err = verify("deadbeef", "cafebabe").unwrap_err();
        assert!(matches!(err, EngineError::ChecksumMismatch { .. }));
    }
}
