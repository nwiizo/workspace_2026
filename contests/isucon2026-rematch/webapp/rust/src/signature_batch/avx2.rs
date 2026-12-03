use super::Input;
use hmac::{Hmac, Mac};
use sha2::{Sha256, compress256};
use std::arch::x86_64::*;

const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];
const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn pad_state(key: &[u8], pad: u8) -> [u32; 8] {
    let mut block = [pad; 64];
    for (byte, key) in block.iter_mut().zip(key) {
        *byte ^= key;
    }
    let mut state = IV;
    compress256(&mut state, &[block.into()]);
    state
}

#[target_feature(enable = "avx2")]
fn rotate<const RIGHT: i32, const LEFT: i32>(v: __m256i) -> __m256i {
    _mm256_or_si256(_mm256_srli_epi32::<RIGHT>(v), _mm256_slli_epi32::<LEFT>(v))
}

#[target_feature(enable = "avx2")]
fn compress(state: [__m256i; 8], digest: [__m256i; 8]) -> [__m256i; 8] {
    let mut w = [_mm256_setzero_si256(); 64];
    w[..8].copy_from_slice(&digest);
    w[8] = _mm256_set1_epi32(0x8000_0000u32 as i32);
    // Already compressed a 64-byte ipad/opad, then a 32-byte digest.
    w[15] = _mm256_set1_epi32(96 * 8);
    for index in 16..64 {
        let x = w[index - 15];
        let y = w[index - 2];
        let s0 = _mm256_xor_si256(
            _mm256_xor_si256(rotate::<7, 25>(x), rotate::<18, 14>(x)),
            _mm256_srli_epi32::<3>(x),
        );
        let s1 = _mm256_xor_si256(
            _mm256_xor_si256(rotate::<17, 15>(y), rotate::<19, 13>(y)),
            _mm256_srli_epi32::<10>(y),
        );
        w[index] = _mm256_add_epi32(
            _mm256_add_epi32(w[index - 16], s0),
            _mm256_add_epi32(w[index - 7], s1),
        );
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
    for index in 0..64 {
        let s1 = _mm256_xor_si256(
            _mm256_xor_si256(rotate::<6, 26>(e), rotate::<11, 21>(e)),
            rotate::<25, 7>(e),
        );
        let ch = _mm256_xor_si256(_mm256_and_si256(e, f), _mm256_andnot_si256(e, g));
        let t1 = _mm256_add_epi32(
            _mm256_add_epi32(_mm256_add_epi32(h, s1), ch),
            _mm256_add_epi32(_mm256_set1_epi32(K[index] as i32), w[index]),
        );
        let s0 = _mm256_xor_si256(
            _mm256_xor_si256(rotate::<2, 30>(a), rotate::<13, 19>(a)),
            rotate::<22, 10>(a),
        );
        let maj = _mm256_xor_si256(
            _mm256_and_si256(a, b),
            _mm256_and_si256(c, _mm256_xor_si256(a, b)),
        );
        let t2 = _mm256_add_epi32(s0, maj);
        h = g;
        g = f;
        f = e;
        e = _mm256_add_epi32(d, t1);
        d = c;
        c = b;
        b = a;
        a = _mm256_add_epi32(t1, t2);
    }
    let output = [a, b, c, d, e, f, g, h];
    std::array::from_fn(|word| _mm256_add_epi32(state[word], output[word]))
}

#[target_feature(enable = "avx2")]
pub(super) fn compute(inputs: &[Input]) -> [[u8; 32]; 8] {
    assert!(!inputs.is_empty() && inputs.len() <= 8);
    assert!(inputs.iter().all(|input| input.key.len() == 32));
    let mut inner = [[0u32; 8]; 8];
    let mut outer = [[0u32; 8]; 8];
    let mut first = [[0u32; 8]; 8];
    for lane in 0..8 {
        let input = &inputs[lane.min(inputs.len() - 1)];
        inner[lane] = pad_state(&input.key, 0x36);
        outer[lane] = pad_state(&input.key, 0x5c);
        // First message can be arbitrary length; all later messages are 32 bytes.
        let mut mac = Hmac::<Sha256>::new_from_slice(&input.key).unwrap();
        mac.update(format!("{}:{}", input.exp, input.image_id).as_bytes());
        let bytes = mac.finalize().into_bytes();
        first[lane] = std::array::from_fn(|word| {
            u32::from_be_bytes(bytes[word * 4..word * 4 + 4].try_into().unwrap())
        });
    }
    let pack = |words: [[u32; 8]; 8]| -> [__m256i; 8] {
        std::array::from_fn(|word| {
            let lanes: [u32; 8] = std::array::from_fn(|lane| words[lane][word]);
            // SAFETY: loadu reads exactly 32 bytes from the eight-element array.
            unsafe { _mm256_loadu_si256(lanes.as_ptr().cast()) }
        })
    };
    let inner = pack(inner);
    let outer = pack(outer);
    let mut digest = pack(first);
    for _ in 1..crate::image_signature::IMAGE_SIGNATURE_ITERATIONS {
        digest = compress(outer, compress(inner, digest));
    }
    let mut signatures = [[0u8; 32]; 8];
    for (word, digest) in digest.into_iter().enumerate() {
        let mut lanes = [0u32; 8];
        // SAFETY: storeu writes exactly 32 bytes into the eight-element array.
        unsafe { _mm256_storeu_si256(lanes.as_mut_ptr().cast(), digest) };
        for lane in 0..8 {
            signatures[lane][word * 4..word * 4 + 4].copy_from_slice(&lanes[lane].to_be_bytes());
        }
    }
    signatures
}
