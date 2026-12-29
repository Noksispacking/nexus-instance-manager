//! Recordings of a connection's graphics channel (MS-RDPEGFX), as its client saw
//! them: a header, then each decompressed message (one or more PDUs) with the time
//! it arrived, from the channel's start. Replayed through IronRDP's pipeline client,
//! they reproduce the session's screen exactly, to test decoders and compositors.
//!
//! Each record: microseconds since the channel started (`u64`), the message's length
//! (`u32`), then its bytes; all little-endian.

use std::io::{self, Read, Write};

pub const GFX_MAGIC: &[u8; 8] = b"NIM-EGFX";
pub const GFX_VERSION: u32 = 1;
/// No message is larger: the server segments at 64 KiB, and a whole message is
/// decompressed into at most that many segments' worth.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// One recorded message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// When it arrived, in microseconds since the channel started.
    pub at_us: u64,
    /// The decompressed message: one or more PDUs.
    pub data: Vec<u8>,
}

/// Where the graphics channel of a recording is saved, beside its H.264 stream.
pub fn path_beside(h264_path: &std::path::Path) -> std::path::PathBuf {
    h264_path.with_extension("gfx")
}

pub fn write_header(out: &mut impl Write) -> io::Result<()> {
    out.write_all(GFX_MAGIC)?;
    out.write_all(&GFX_VERSION.to_le_bytes())
}

pub fn write_message(out: &mut impl Write, at_us: u64, data: &[u8]) -> io::Result<()> {
    let length = u32::try_from(data.len()).map_err(|_| io::Error::other("message too large"))?;
    out.write_all(&at_us.to_le_bytes())?;
    out.write_all(&length.to_le_bytes())?;
    out.write_all(data)
}

/// Reads a whole recording.
pub fn read_messages(mut input: impl Read) -> io::Result<Vec<Message>> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    let mut magic = [0u8; 8];
    input.read_exact(&mut magic)?;
    let mut version = [0u8; 4];
    input.read_exact(&mut version)?;
    if &magic != GFX_MAGIC || u32::from_le_bytes(version) != GFX_VERSION {
        return Err(invalid("not a NIM graphics channel recording"));
    }
    let mut messages = Vec::new();
    loop {
        let mut at = [0u8; 8];
        match input.read_exact(&mut at) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(messages),
            Err(e) => return Err(e),
        }
        let mut length = [0u8; 4];
        input.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        if length > MAX_MESSAGE {
            return Err(invalid("message too large"));
        }
        let mut data = vec![0u8; length];
        input.read_exact(&mut data)?;
        messages.push(Message {
            at_us: u64::from_le_bytes(at),
            data,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recordings_round_trip() {
        let mut file = Vec::new();
        write_header(&mut file).unwrap();
        write_message(&mut file, 0, &[1, 2, 3]).unwrap();
        write_message(&mut file, 16_667, &[9; 300]).unwrap();
        let messages = read_messages(file.as_slice()).unwrap();
        assert_eq!(
            messages,
            vec![
                Message {
                    at_us: 0,
                    data: vec![1, 2, 3]
                },
                Message {
                    at_us: 16_667,
                    data: vec![9; 300]
                },
            ]
        );
        assert!(read_messages(&b"NIM-H264\x01\0\0\0"[..]).is_err());
        // A message cut short is an error, not a silent end.
        assert!(read_messages(&file[..file.len() - 1]).is_err());
    }

    #[test]
    fn sits_beside_the_stream() {
        assert_eq!(
            path_beside(std::path::Path::new(r"captures\a-1.h264s")),
            std::path::PathBuf::from(r"captures\a-1.gfx")
        );
    }
}
