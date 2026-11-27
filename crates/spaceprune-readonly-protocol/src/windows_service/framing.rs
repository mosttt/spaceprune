//! Bounded byte-stream frames. Transport polling never extends the caller's deadline.
use serde::{Serialize, de::DeserializeOwned};
use spaceprune_windows_elevation::LocalPipe;
use std::{io, thread, time::Duration};

fn transfer(
    size: usize,
    stop: &impl Fn() -> bool,
    mut chunk: impl FnMut(usize, usize) -> io::Result<usize>,
) -> io::Result<()> {
    let mut offset = 0;
    while offset < size {
        if stop() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let end = (offset + 16384).min(size);
        match chunk(offset, end) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) if n <= end - offset => offset += n,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn read_bytes(
    limit: usize,
    stop: &impl Fn() -> bool,
    mut read: impl FnMut(&mut [u8]) -> io::Result<usize>,
) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    transfer(4, stop, |i, j| read(&mut header[i..j]))?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; size];
    transfer(size, stop, |i, j| read(&mut body[i..j]))?;
    Ok(body)
}
pub(super) fn read_frame<T: DeserializeOwned>(
    pipe: &LocalPipe,
    limit: usize,
    stop: impl Fn() -> bool,
) -> io::Result<T> {
    Ok(serde_json::from_slice(&read_bytes(limit, &stop, |buf| {
        pipe.try_read(buf)
    })?)?)
}
struct CappedWriter<W> {
    output: W,
    remaining: usize,
}

impl<W: io::Write> io::Write for CappedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let written = self.output.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

// Envelope headroom must never increase the caller's output allowance.
pub(super) fn payload_fits(value: &impl Serialize, budget: usize) -> bool {
    serde_json::to_writer(
        CappedWriter {
            output: io::sink(),
            remaining: budget,
        },
        value,
    )
    .is_ok()
}

pub(super) fn write_frame(
    pipe: &LocalPipe,
    value: &impl Serialize,
    limit: usize,
    stop: impl Fn() -> bool,
) -> io::Result<()> {
    let mut writer = CappedWriter {
        output: Vec::new(),
        remaining: limit.min(u32::MAX as usize),
    };
    serde_json::to_writer(&mut writer, value)?;
    let body = writer.output;
    for bytes in [&(body.len() as u32).to_be_bytes()[..], &body] {
        transfer(bytes.len(), &stop, |i, j| pipe.try_write(&bytes[i..j]))?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    #[test]
    fn writer_rejects_an_overflow_before_appending() {
        use std::io::Write;
        let mut writer = CappedWriter {
            output: vec![1],
            remaining: 2,
        };
        writer.write_all(&[2, 3]).unwrap();
        assert_eq!(
            writer.write(&[4]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(writer.output, [1, 2, 3]);
    }
    #[test]
    fn envelope_headroom_does_not_raise_the_payload_budget() {
        let body = "x".repeat(crate::MAX_REQUEST_BYTES - 2);
        assert!(payload_fits(&body, crate::MAX_REQUEST_BYTES));
        assert!(!payload_fits(&body, crate::MAX_REQUEST_BYTES - 1));
        let frame = super::super::ServiceRequestEnvelope::Request {
            protocol_version: super::super::SERVICE_PROTOCOL_VERSION,
            operation: crate::OperationContext::default().transfer().unwrap(),
            body,
        };
        assert!(payload_fits(&frame, super::super::REQUEST_FRAME_LIMIT));
        assert!(!payload_fits(&frame, crate::MAX_REQUEST_BYTES));
    }

    #[test]
    fn fragmented_frames_consume_exactly_one_message() {
        let mut stream = &b"\0\0\0\x03abcNEXT"[..];
        assert_eq!(
            read_bytes(3, &|| false, |buf| stream.read(&mut buf[..1])).unwrap(),
            b"abc"
        );
        assert_eq!(stream, b"NEXT");
    }
    #[test]
    fn rejects_oversized_empty_and_truncated_frames() {
        for mut stream in [
            &b"\xff\xff\xff\xff"[..],
            b"\0\0\0\0",
            b"\0\0\0\x02X",
            b"\0\0",
        ] {
            assert!(read_bytes(4, &|| false, |buf| stream.read(buf)).is_err());
        }
    }
    #[test]
    fn checks_stop_after_would_block_and_between_chunks() {
        for blocked in [true, false] {
            let called = std::cell::Cell::new(false);
            let result = transfer(17000, &|| called.get(), |i, j| {
                called.set(true);
                if blocked {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    Ok(j - i)
                }
            });
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        }
    }
}
