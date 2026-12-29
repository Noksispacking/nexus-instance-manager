//! H.264 streams as the graphics pipeline carries them (Annex B access units), and
//! the file format recordings of them are saved in: a header, then each access unit
//! as a little-endian `u32` length and its bytes, in the order received.

use std::io::{self, Read, Write};

/// The start of a recording: format name and version.
pub const STREAM_MAGIC: &[u8; 8] = b"NIM-H264";
pub const STREAM_VERSION: u32 = 1;
/// No access unit in a recording is larger (a 1080p key frame is far smaller).
pub const MAX_ACCESS_UNIT: usize = 16 * 1024 * 1024;

/// The NAL unit types in an Annex B access unit (the five low bits of the byte
/// after each start code).
pub fn nal_types(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        while at + 3 <= data.len() {
            // A start code is 00 00 01 (a four-byte 00 00 00 01 ends the same way).
            if data[at] == 0 && data[at + 1] == 0 && data[at + 2] == 1 {
                at += 3;
                let header = *data.get(at)?;
                return Some(header & 0x1F);
            }
            at += 1;
        }
        None
    })
}

/// Whether the access unit holds a key frame (an IDR slice, NAL type 5), from
/// which a decoder can start.
pub fn is_key_frame(data: &[u8]) -> bool {
    nal_types(data).any(|kind| kind == 5)
}

/// Writes the header of a recording.
pub fn write_header(out: &mut impl Write) -> io::Result<()> {
    out.write_all(STREAM_MAGIC)?;
    out.write_all(&STREAM_VERSION.to_le_bytes())
}

/// Appends one access unit to a recording.
pub fn write_access_unit(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let length =
        u32::try_from(data.len()).map_err(|_| io::Error::other("access unit too large"))?;
    out.write_all(&length.to_le_bytes())?;
    out.write_all(data)
}

/// Reads a whole recording: its access units, in order.
pub fn read_stream(mut input: impl Read) -> io::Result<Vec<Vec<u8>>> {
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, what.to_owned());
    let mut magic = [0u8; 8];
    input.read_exact(&mut magic)?;
    let mut version = [0u8; 4];
    input.read_exact(&mut version)?;
    if &magic != STREAM_MAGIC || u32::from_le_bytes(version) != STREAM_VERSION {
        return Err(invalid("not a NIM H.264 recording"));
    }
    let mut units = Vec::new();
    loop {
        let mut length = [0u8; 4];
        match input.read_exact(&mut length) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(units),
            Err(e) => return Err(e),
        }
        let length = u32::from_le_bytes(length) as usize;
        if length > MAX_ACCESS_UNIT {
            return Err(invalid("access unit too large"));
        }
        let mut unit = vec![0u8; length];
        input.read_exact(&mut unit)?;
        units.push(unit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_key_frames() {
        // SPS (7), PPS (8), IDR slice (5), with three- and four-byte start codes.
        let key = [
            0, 0, 0, 1, 0x67, 9, 9, 0, 0, 1, 0x68, 9, 0, 0, 0, 1, 0x65, 1, 2,
        ];
        assert_eq!(nal_types(&key).collect::<Vec<_>>(), vec![7, 8, 5]);
        assert!(is_key_frame(&key));
        // A non-IDR slice (1) only.
        assert!(!is_key_frame(&[0, 0, 1, 0x41, 7, 7]));
        assert!(!is_key_frame(&[0, 0, 1]));
        assert!(!is_key_frame(&[]));
    }

    #[test]
    fn recordings_round_trip() {
        let mut file = Vec::new();
        write_header(&mut file).unwrap();
        write_access_unit(&mut file, &[1, 2, 3]).unwrap();
        write_access_unit(&mut file, &[]).unwrap();
        write_access_unit(&mut file, &[9; 300]).unwrap();
        let units = read_stream(file.as_slice()).unwrap();
        assert_eq!(units, vec![vec![1, 2, 3], vec![], vec![9; 300]]);
        assert!(read_stream(&b"NOTVALID\x01\0\0\0"[..]).is_err());
        // A unit cut short is an error, not a silent end.
        assert!(read_stream(&file[..file.len() - 1]).is_err());
    }
}
