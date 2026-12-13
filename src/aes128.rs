//! Port of daemon/src/aes128.c
//!
//! Minimal AES-128 block cipher (FIPS-197), enough to resolve BLE random
//! addresses and read the battery in the AirPods' adverts. Built in so that
//! the daemon needs nothing more at runtime. Not constant-time: only used on
//! public advertisement data with a key that never leaves this machine.

#[rustfmt::skip]
static SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

/// Multiplication by x in GF(2^8)
fn xtime(b: u8) -> u8 {
    (b << 1) ^ if b & 0x80 != 0 { 0x1b } else { 0x00 }
}

/// 11 round keys of 16 bytes (FIPS-197 5.2)
fn expand_key(key: &[u8; 16]) -> [u8; 176] {
    let mut round_keys = [0u8; 176];
    let mut rcon: u8 = 0x01;

    round_keys[..16].copy_from_slice(key);
    let mut i = 16;
    while i < 176 {
        let mut t = [0u8; 4];
        t.copy_from_slice(&round_keys[i - 4..i]);
        if i % 16 == 0 {
            // RotWord, SubWord, Rcon
            let first = t[0];
            t[0] = SBOX[t[1] as usize] ^ rcon;
            t[1] = SBOX[t[2] as usize];
            t[2] = SBOX[t[3] as usize];
            t[3] = SBOX[first as usize];
            rcon = xtime(rcon);
        }
        for j in 0..4 {
            round_keys[i + j] = round_keys[i - 16 + j] ^ t[j];
        }
        i += 4;
    }
    round_keys
}

/// SubBytes and ShiftRows together; the state is column-major
fn sub_shift(s: &mut [u8; 16]) {
    let mut t = [0u8; 16];
    for c in 0..4 {
        for r in 0..4 {
            t[4 * c + r] = SBOX[s[4 * ((c + r) % 4) + r] as usize];
        }
    }
    *s = t;
}

fn mix_columns(s: &mut [u8; 16]) {
    for col in s.as_chunks_mut::<4>().0 {
        let all = col[0] ^ col[1] ^ col[2] ^ col[3];
        let first = col[0];
        col[0] ^= all ^ xtime(col[0] ^ col[1]);
        col[1] ^= all ^ xtime(col[1] ^ col[2]);
        col[2] ^= all ^ xtime(col[2] ^ col[3]);
        col[3] ^= all ^ xtime(col[3] ^ first);
    }
}

fn add_round_key(s: &mut [u8; 16], round_key: &[u8]) {
    for (b, k) in s.iter_mut().zip(round_key) {
        *b ^= k;
    }
}

/// Encrypt one 16-byte block
pub fn aes128_encrypt_block(key: &[u8; 16], input: &[u8; 16]) -> [u8; 16] {
    let round_keys = expand_key(key);
    let mut s = *input;

    add_round_key(&mut s, &round_keys[..16]);
    for round in 1..10 {
        sub_shift(&mut s);
        mix_columns(&mut s);
        add_round_key(&mut s, &round_keys[16 * round..16 * round + 16]);
    }
    sub_shift(&mut s);
    add_round_key(&mut s, &round_keys[160..]);
    s
}

// ============================================================================
// Decryption (FIPS-197 5.3)
// ============================================================================

/// The inverse S-box, derived from the S-box rather than typed again
fn inv_sbox() -> &'static [u8; 256] {
    static INV: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    INV.get_or_init(|| {
        let mut inv = [0u8; 256];
        for (i, &v) in SBOX.iter().enumerate() {
            inv[v as usize] = i as u8;
        }
        inv
    })
}

/// Multiplication in GF(2^8)
fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

/// InvShiftRows and InvSubBytes together
fn inv_shift_sub(s: &mut [u8; 16]) {
    let inv = inv_sbox();
    let mut t = [0u8; 16];
    for c in 0..4 {
        for r in 0..4 {
            t[4 * ((c + r) % 4) + r] = inv[s[4 * c + r] as usize];
        }
    }
    *s = t;
}

fn inv_mix_columns(s: &mut [u8; 16]) {
    for col in s.as_chunks_mut::<4>().0 {
        let (a0, a1, a2, a3) = (col[0], col[1], col[2], col[3]);
        col[0] = gmul(a0, 14) ^ gmul(a1, 11) ^ gmul(a2, 13) ^ gmul(a3, 9);
        col[1] = gmul(a0, 9) ^ gmul(a1, 14) ^ gmul(a2, 11) ^ gmul(a3, 13);
        col[2] = gmul(a0, 13) ^ gmul(a1, 9) ^ gmul(a2, 14) ^ gmul(a3, 11);
        col[3] = gmul(a0, 11) ^ gmul(a1, 13) ^ gmul(a2, 9) ^ gmul(a3, 14);
    }
}

/// Decrypt one 16-byte block (battery levels in the AirPods' adverts)
pub fn aes128_decrypt_block(key: &[u8; 16], input: &[u8; 16]) -> [u8; 16] {
    let round_keys = expand_key(key);
    let mut s = *input;

    add_round_key(&mut s, &round_keys[160..]);
    for round in (1..=9).rev() {
        inv_shift_sub(&mut s);
        add_round_key(&mut s, &round_keys[16 * round..16 * round + 16]);
        inv_mix_columns(&mut s);
    }
    inv_shift_sub(&mut s);
    add_round_key(&mut s, &round_keys[..16]);
    s
}
