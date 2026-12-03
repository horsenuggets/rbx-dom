use crate::{chunk::ChunkBuilder, core::RbxReadExt, CompressionType};

#[test]
fn read_declared_lengths_reject_truncation_and_overflow() {
    let huge_length = u32::MAX.to_le_bytes();
    assert!(huge_length.as_slice().read_binary_string().is_err());
    assert!(huge_length.as_slice().read_string().is_err());
    assert!([0u8; 3]
        .as_slice()
        .read_interleaved_bytes::<4>(u32::MAX as usize)
        .is_err());
    assert!([]
        .as_slice()
        .read_interleaved_bytes::<4>(usize::MAX)
        .is_err());
    assert!([3, 0, 0, 0, b'a'].as_slice().read_string().is_err());
}

#[test]
fn referent_deltas_wrap_without_panicking() {
    // Two deltas of i32::MAX wrap to -2 in the signed 32-bit wire format.
    let bytes = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xfe];
    let actual: Vec<_> = bytes.as_slice().read_referent_array(2).unwrap().collect();
    assert_eq!(actual, [i32::MAX, -2]);
}

#[test]
fn read_interleaved_bytes() {
    #[rustfmt::skip]
    let mut input: &[u8] = &[
        0, 0, 0,
        1, 1, 1,
        2, 2, 2,
        3, 3, 3,
        4, 4, 4,
        5, 5, 5,
        6, 6, 6,
        7, 7, 7,
        8, 8, 8,
        9, 9, 9,
        10, 10, 10,
        11, 11, 11,
        12, 12, 12,
        13, 13, 13,
        14, 14, 14,
        15, 15, 15,
    ];

    let expected = &[
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    ];

    let result: Vec<_> = input
        .read_interleaved_bytes::<16>(expected.len())
        .unwrap()
        .collect();

    assert_eq!(result, expected)
}

#[test]
fn write_interleaved_bytes() {
    let input: [[u8; 16]; 3] = [
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    ];

    #[rustfmt::skip]
    let expected = &[
            0, 0, 0,
            1, 1, 1,
            2, 2, 2,
            3, 3, 3,
            4, 4, 4,
            5, 5, 5,
            6, 6, 6,
            7, 7, 7,
            8, 8, 8,
            9, 9, 9,
            10, 10, 10,
            11, 11, 11,
            12, 12, 12,
            13, 13, 13,
            14, 14, 14,
            15, 15, 15,
        ];

    let mut chunk = ChunkBuilder::new(b"ASDF", CompressionType::None);
    chunk.write_interleaved_bytes(input).unwrap();

    let mut dump = Vec::new();
    chunk.dump(&mut dump).unwrap();

    // the first 16 bytes are the chunk header
    let result = &dump[16..];

    assert_eq!(result, expected);
}
