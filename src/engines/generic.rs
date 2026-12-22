use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Encoded, engine_error};
use crate::error::AppError;
use crate::level::Level;

pub const SUFFIX: &str = ".zst";

fn zstd_level(level: Level) -> i32 {
    match level {
        Level::Low => 3,
        Level::Medium => 9,
        Level::High => 15,
        Level::Extra => 19,
    }
}

/// Compresses any file with zstd.
pub fn compress(input: &Path, output: &Path, level: Level, cancel: &AtomicBool) -> Result<Encoded, AppError> {
    let err = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::StorageFull { AppError::io(&e) } else { engine_error("zstd", &e) }
    };
    let mut src = Abortable { inner: BufReader::new(File::open(input).map_err(|e| AppError::io(&e))?), cancel };
    let dst = BufWriter::new(File::create(output).map_err(|e| AppError::io(&e))?);
    let mut encoder = zstd::stream::Encoder::new(dst, zstd_level(level)).map_err(err)?;
    std::io::copy(&mut src, &mut encoder).map_err(err)?;
    encoder.finish().map_err(err)?.flush().map_err(err)?;
    Ok(Encoded::Written { note: format!("zstd level {}", zstd_level(level)) })
}

/// zstd runs inside Minifold, so no process can be killed: reading stops once the user aborts.
struct Abortable<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for Abortable<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            // Not ErrorKind::Interrupted: io::copy retries that forever.
            return Err(std::io::Error::other("aborted by the user"));
        }
        self.inner.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abort_stops_compression() {
        let input = crate::engines::tests::temp_file("generic-abort.log", &b"line\n".repeat(200_000));
        let output = input.with_extension("zst");
        let err = compress(&input, &output, Level::Extra, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.code, crate::error::ErrorCode::EngineFailed);
    }
}
