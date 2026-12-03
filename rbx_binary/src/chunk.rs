use std::{
    fmt,
    io::{self, Read, Write},
    str,
};

use crate::{
    core::{RbxReadExt, RbxWriteExt},
    deserializer::DecodeLimits,
    serializer::CompressionType,
};

const ZSTD_MAGIC_NUMBER: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

/// Represents one chunk from a binary model file.
#[derive(Debug)]
pub struct Chunk {
    pub name: [u8; 4],
    pub data: Vec<u8>,
}

impl Chunk {
    /// Reads and decodes a `Chunk` from the given reader.
    #[cfg(any(test, feature = "unstable_text_format"))]
    pub fn decode<R: Read>(reader: R) -> io::Result<Chunk> {
        Self::decode_with_limits(reader, None, &mut 0)
    }

    pub(crate) fn decode_with_limits<R: Read>(
        mut reader: R,
        limits: Option<DecodeLimits>,
        total_bytes: &mut usize,
    ) -> io::Result<Chunk> {
        let header = decode_chunk_header(&mut reader)?;
        let len = header.len as usize;
        let compressed_len = header.compressed_len as usize;
        let next_total = total_bytes.checked_add(len).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Total decoded byte count overflow",
            )
        })?;

        if let Some(limits) = limits {
            if len > limits.max_chunk_bytes || compressed_len > limits.max_chunk_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Decode chunk byte limit exceeded",
                ));
            }
            if next_total > limits.max_total_bytes || compressed_len > limits.max_total_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Decode total byte limit exceeded",
                ));
            }
        }

        log::trace!("{header}");

        let data = if compressed_len == 0 {
            reader.read_exact_bytes(len)?
        } else {
            let compressed_data = reader.read_exact_bytes(compressed_len)?;
            // Decompress into a fixed, fallibly allocated output. Neither codec
            // may grow the output beyond the validated declared length.
            let mut data = Vec::new();
            data.try_reserve_exact(len).map_err(io::Error::other)?;
            data.resize(len, 0);
            let written = if compressed_data.starts_with(ZSTD_MAGIC_NUMBER) {
                zstd::bulk::decompress_to_buffer(&compressed_data, data.as_mut_slice())?
            } else {
                lz4_flex::block::decompress_into(&compressed_data, &mut data)
                    .map_err(io::Error::other)?
            };
            if written != len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Decompressed chunk length mismatch",
                ));
            }
            data
        };

        *total_bytes = next_total;
        Ok(Chunk {
            name: header.name,
            data,
        })
    }
}

/// Holds a chunk that is currently being written.
///
/// This type intended to be written into via io::Write and then dumped into the
/// output stream all at once. It handles compression and chunk header output
/// automatically.
#[must_use]
pub struct ChunkBuilder {
    chunk_name: &'static [u8],
    compression: CompressionType,
    buffer: Vec<u8>,
}

impl ChunkBuilder {
    /// Creates a new `ChunkBuilder` with the given name and compression
    /// setting.
    pub fn new(chunk_name: &'static [u8], compression: CompressionType) -> Self {
        ChunkBuilder {
            chunk_name,
            compression,
            buffer: Vec::new(),
        }
    }

    /// Reserve bytes and use a closure to initialize them.
    pub fn initialize_bytes_with(&mut self, len: usize, initialize_bytes: impl FnOnce(&mut [u8])) {
        let current_len = self.buffer.len();
        self.buffer.extend(core::iter::repeat_n(0, len));
        initialize_bytes(&mut self.buffer[current_len..]);
    }

    /// Consume the chunk and write it to the given writer.
    pub fn dump<W: Write>(self, mut writer: W) -> io::Result<()> {
        writer.write_all(self.chunk_name)?;

        match self.compression {
            CompressionType::Lz4 => {
                let compressed = lz4_flex::block::compress(&self.buffer);

                writer.write_le_u32(compressed.len() as u32)?;
                writer.write_le_u32(self.buffer.len() as u32)?;
                writer.write_le_u32(0)?;

                writer.write_all(&compressed)?;
            }
            CompressionType::None => {
                writer.write_le_u32(0)?;
                writer.write_le_u32(self.buffer.len() as u32)?;
                writer.write_le_u32(0)?;

                writer.write_all(&self.buffer)?;
            }
            CompressionType::Zstd => {
                let compressed = zstd::bulk::compress(&self.buffer, 0)?;

                writer.write_le_u32(compressed.len() as u32)?;
                writer.write_le_u32(self.buffer.len() as u32)?;
                writer.write_le_u32(0)?;

                // ZSTD includes the magic number when compressing so we don't
                // have to write it manually
                writer.write_all(&compressed)?;
            }
        }

        Ok(())
    }
}

impl Write for ChunkBuilder {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buffer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct ChunkHeader {
    /// 4-byte short name for the chunk, like "INST" or "PRNT"
    name: [u8; 4],

    /// The length of the chunk's compressed data. For uncompressed chunks, this
    /// is always zero.
    compressed_len: u32,

    /// The length that the chunk's data will have when decompressed. For
    /// uncompressed chunks, this is their length as-is.
    len: u32,

    /// Always zero.
    reserved: u32,
}

impl fmt::Display for ChunkHeader {
    fn fmt(&self, output: &mut fmt::Formatter) -> fmt::Result {
        let name = if let Ok(name) = str::from_utf8(&self.name) {
            name.to_owned()
        } else {
            format!("{:?}", self.name)
        };

        write!(
            output,
            "Chunk \"{}\" (compressed: {}, len: {}, reserved: {})",
            name, self.compressed_len, self.len, self.reserved
        )
    }
}

fn decode_chunk_header<R: Read>(source: &mut R) -> io::Result<ChunkHeader> {
    let mut name = [0; 4];
    source.read_exact(&mut name)?;

    let compressed_len = source.read_le_u32()?;
    let len = source.read_le_u32()?;
    let reserved = source.read_le_u32()?;

    if reserved != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Chunk reserved space was not zero",
        ));
    }

    Ok(ChunkHeader {
        name,
        compressed_len,
        len,
        reserved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> DecodeLimits {
        DecodeLimits {
            max_instances: 0,
            max_depth: 0,
            max_chunk_bytes: 64,
            max_total_bytes: 96,
        }
    }

    fn encoded(compression: CompressionType, data: &[u8]) -> Vec<u8> {
        let mut chunk = ChunkBuilder::new(b"TEST", compression);
        chunk.write_all(data).unwrap();
        let mut file = Vec::new();
        chunk.dump(&mut file).unwrap();
        file
    }

    #[test]
    fn chunk_limits_precede_payload_reads_and_track_total_output() {
        for compression in [
            CompressionType::None,
            CompressionType::Lz4,
            CompressionType::Zstd,
        ] {
            let bytes = encoded(compression, &[7; 48]);
            let mut total = 0;
            assert_eq!(
                Chunk::decode_with_limits(bytes.as_slice(), Some(limits()), &mut total)
                    .unwrap()
                    .data,
                [7; 48]
            );
            assert_eq!(total, 48);
            Chunk::decode_with_limits(bytes.as_slice(), Some(limits()), &mut total).unwrap();
            assert_eq!(total, 96);
            assert!(
                Chunk::decode_with_limits(bytes.as_slice(), Some(limits()), &mut total)
                    .unwrap_err()
                    .to_string()
                    .contains("total byte limit")
            );
            assert_eq!(total, 96);
        }
        for (compressed, decoded) in [(0u32, u32::MAX), (u32::MAX, 1)] {
            let mut bytes = b"TEST".to_vec();
            bytes.write_le_u32(compressed).unwrap();
            bytes.write_le_u32(decoded).unwrap();
            bytes.write_le_u32(0).unwrap();
            assert!(
                Chunk::decode_with_limits(bytes.as_slice(), Some(limits()), &mut 0)
                    .unwrap_err()
                    .to_string()
                    .contains("chunk byte limit")
            );
        }
    }

    #[test]
    fn malformed_chunks_return_errors_without_panics() {
        for compression in [
            CompressionType::None,
            CompressionType::Lz4,
            CompressionType::Zstd,
        ] {
            let bytes = encoded(compression, &[7; 32]);
            assert!(Chunk::decode(&bytes[..bytes.len() - 1]).is_err());
            for len in [1u32, 33] {
                let mut malformed = bytes.clone();
                malformed[8..12].copy_from_slice(&len.to_le_bytes());
                if matches!(compression, CompressionType::None) && len == 1 {
                    continue; // An uncompressed stream has no independent length marker.
                }
                assert!(Chunk::decode(malformed.as_slice()).is_err());
            }
        }
        let mut bytes = encoded(CompressionType::None, &[]);
        bytes[12] = 1;
        assert!(Chunk::decode(bytes.as_slice()).is_err());
        for short_len in 1..4u32 {
            let mut bytes = b"TEST".to_vec();
            bytes.write_le_u32(short_len).unwrap();
            bytes.write_le_u32(16).unwrap();
            bytes.write_le_u32(0).unwrap();
            bytes.extend(vec![0xff; short_len as usize]);
            assert!(Chunk::decode(bytes.as_slice()).is_err());
        }
    }
}
