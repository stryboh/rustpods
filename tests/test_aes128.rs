//! Port of daemon/tests/test_aes128.c: AES-128 against the FIPS-197 vectors

use rustpods::aes128::{aes128_decrypt_block, aes128_encrypt_block};

#[test]
fn fips197_appendix_b() {
    let key = [
        0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f,
        0x3c,
    ];
    let plain = [
        0x32, 0x43, 0xf6, 0xa8, 0x88, 0x5a, 0x30, 0x8d, 0x31, 0x31, 0x98, 0xa2, 0xe0, 0x37, 0x07,
        0x34,
    ];
    let expected = [
        0x39, 0x25, 0x84, 0x1d, 0x02, 0xdc, 0x09, 0xfb, 0xdc, 0x11, 0x85, 0x97, 0x19, 0x6a, 0x0b,
        0x32,
    ];
    assert_eq!(aes128_encrypt_block(&key, &plain), expected);
}

fn c1() -> ([u8; 16], [u8; 16]) {
    let mut key = [0u8; 16];
    let mut block = [0u8; 16];
    for i in 0..16 {
        key[i] = i as u8;
        block[i] = (i * 0x11) as u8;
    }
    (key, block)
}

const C1_CIPHER: [u8; 16] = [
    0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4, 0xc5, 0x5a,
];

#[test]
fn fips197_appendix_c1() {
    let (key, mut block) = c1();
    // In place
    block = aes128_encrypt_block(&key, &block);
    assert_eq!(block, C1_CIPHER);
}

/// FIPS-197 C.1, the other way, and back
#[test]
fn decrypt() {
    let (key, plain) = c1();
    let mut block = aes128_decrypt_block(&key, &C1_CIPHER);
    assert_eq!(block, plain);

    block = aes128_encrypt_block(&key, &block);
    block = aes128_decrypt_block(&key, &block);
    assert_eq!(block, plain);
}
