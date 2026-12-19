//! Byte-exact port of Go 1.27+/1.28 `compress/flate` level-6 (`DefaultCompression`)
//! encoder (`fastEncL6` + `deflateFast` + `huffmanBitWriter`) so gzipped upstream
//! request bodies match `agy` (Go `compress/gzip`) byte for byte (same deflate bytes,
//! same `Content-Length`).

const MAX_MATCH_LENGTH: usize = 258;
const BASE_MATCH_LENGTH: i32 = 3;
const BASE_MATCH_OFFSET: i32 = 1;
const MAX_MATCH_OFFSET: i32 = 1 << 15; // 32768
const MAX_STORE_BLOCK_SIZE: usize = 65535;

const TABLE_BITS: u32 = 15;
const TABLE_SIZE: usize = 1 << TABLE_BITS; // 32768
const HASH_SHORT_BYTES: u32 = 4;
const HASH_LONG_BYTES: u32 = 7;

const ALLOC_HISTORY: usize = MAX_STORE_BLOCK_SIZE * 5;
const BUFFER_RESET: i32 = (1i32 << 30) + ((1i32 << 30) - 1) - (ALLOC_HISTORY as i32) - (MAX_STORE_BLOCK_SIZE as i32);
// Note: in Go: (1 << 31) - allocHistory - maxStoreBlockSize - 1 = i32::MAX - allocHistory - maxStoreBlockSize

const PRIME_4_BYTES: u32 = 2654435761;
const PRIME_7_BYTES: u64 = 58295818150454627;

const END_BLOCK_MARKER: usize = 256;
const LENGTH_CODES_START: usize = 257;
const LITERAL_COUNT: usize = 286;
const OFFSET_CODE_COUNT: usize = 30;
const CODEGEN_CODE_COUNT: usize = 19;
const BAD_CODE: u8 = 255;
const MAX_PREDEFINED_TOKENS: u16 = 250;
const MAX_BITS_LIMIT: usize = 16;

const LENGTH_SHIFT: u32 = 22;
const OFFSET_MASK: u32 = (1 << LENGTH_SHIFT) - 1;
const MATCH_TYPE: u32 = 1 << 30;
const MATCH_OFFSET_ONLY_MASK: u32 = 0xffff;

const LENGTH_EXTRA_BITS_MIN_CODE: usize = 8;
const OFFSET_EXTRA_BITS_MIN_CODE: usize = 4;

const LENGTH_CODES: [u8; 256] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14, 14, 14, 14, 15, 15, 15, 15,
    16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 18, 18, 19, 19, 19, 19, 19,
    19, 19, 19, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 20, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21,
    21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 23, 23, 23, 23, 23, 23, 23,
    23, 23, 23, 23, 23, 23, 23, 23, 23, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24,
    24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25,
    25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26,
    26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 28,
];

const LENGTH_CODES1: [u8; 256] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 13, 13, 14, 14, 14, 14, 15, 15, 15, 15, 16, 16, 16,
    16, 17, 17, 17, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 18, 18, 19, 19, 19, 19, 19, 19, 19, 19, 20, 20, 20, 20,
    20, 20, 20, 20, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22, 22,
    22, 22, 22, 22, 22, 22, 22, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 23, 24, 24, 24, 24, 24, 24,
    24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25,
    25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26,
    26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 29,
];

const OFFSET_CODES: [u32; 256] = [
    0, 1, 2, 3, 4, 4, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7, 8, 8, 8, 8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 9, 10, 10, 10, 10, 10,
    10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13,
    13, 13, 13, 13, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14,
    14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14,
    14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
];

const OFFSET_CODES14: [u32; 256] = [
    14, 15, 16, 17, 18, 18, 19, 19, 20, 20, 20, 20, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 22, 23, 23, 23, 23, 23,
    23, 23, 23, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 25, 25, 25,
    25, 25, 25, 25, 25, 25, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26, 26,
    26, 26, 26, 26, 26, 26, 26, 26, 26, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27,
    27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 28, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29,
    29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29,
    29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29, 29,
];

const LENGTH_EXTRA_BITS: [u8; 32] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0, 0, 0, 0,
];
const LENGTH_BASE: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 255, 0,
    0, 0,
];
const OFFSET_EXTRA_BITS: [i8; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14,
];
const OFFSET_COMBINED: [u32; 32] = [
    0x0, 0x0, 0x0, 0x0, 0x401, 0x601, 0x802, 0xc02, 0x1003, 0x1803, 0x2004, 0x3004, 0x4005, 0x6005, 0x8006, 0xc006,
    0x10007, 0x18007, 0x20008, 0x30008, 0x40009, 0x60009, 0x8000a, 0xc000a, 0x10000b, 0x18000b, 0x20000c, 0x30000c,
    0x40000d, 0x60000d, 0x0, 0x0,
];
const CODEGEN_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

#[inline]
fn load_le32(b: &[u8], i: i32) -> u32 {
    let i = i as usize;
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

#[inline]
fn load_le64(b: &[u8], i: i32) -> u64 {
    let i = i as usize;
    u64::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3], b[i + 4], b[i + 5], b[i + 6], b[i + 7]])
}

#[inline]
fn hash_short(u: u64) -> usize {
    const _: () = assert!(HASH_SHORT_BYTES == 4);
    ((u as u32).wrapping_mul(PRIME_4_BYTES) >> (32 - TABLE_BITS)) as usize
}

#[inline]
fn hash_long(u: u64) -> usize {
    const _: () = assert!(HASH_LONG_BYTES == 7);
    (((u << (64 - 56)).wrapping_mul(PRIME_7_BYTES)) >> (64 - TABLE_BITS)) as usize
}

#[inline]
fn offset_code(off: u32) -> u32 {
    if off < 256 {
        OFFSET_CODES[off as usize]
    } else {
        OFFSET_CODES14[((off >> 7) as u8) as usize]
    }
}

#[inline]
fn match_len(a: &[u8], b: &[u8]) -> usize {
    let mut n = 0usize;
    let mut left = a.len();
    while left >= 8 {
        let av = u64::from_le_bytes(a[n..n + 8].try_into().unwrap());
        let bv = u64::from_le_bytes(b[n..n + 8].try_into().unwrap());
        let diff = av ^ bv;
        if diff != 0 {
            return n + ((diff.trailing_zeros() >> 3) as usize);
        }
        n += 8;
        left -= 8;
    }
    let ra = &a[n..];
    let rb = &b[n..n + ra.len()];
    for i in 0..ra.len() {
        if ra[i] != rb[i] {
            break;
        }
        n += 1;
    }
    n
}

// ------------------------------------------------------------ Tokens (Go token.go)

struct Tokens {
    extra_hist: [u16; 32],
    off_hist: [u16; 32],
    lit_hist: [u16; 256],
    n_filled: i32,
    n: u16,
    tokens: Vec<u32>,
}

impl Tokens {
    fn new() -> Self {
        Tokens {
            extra_hist: [0; 32],
            off_hist: [0; 32],
            lit_hist: [0; 256],
            n_filled: 0,
            n: 0,
            tokens: vec![0u32; 65536],
        }
    }

    fn reset(&mut self) {
        if self.n == 0 {
            return;
        }
        self.n = 0;
        self.n_filled = 0;
        self.lit_hist.fill(0);
        self.extra_hist.fill(0);
        self.off_hist.fill(0);
    }

    #[inline]
    fn emit_literals(&mut self, lit: &[u8]) {
        for &v in lit {
            self.tokens[self.n as usize] = v as u32;
            self.lit_hist[v as usize] += 1;
            self.n += 1;
        }
    }

    #[inline]
    fn add_match_long(&mut self, mut xlength: i32, mut xoffset: u32) {
        let oc = offset_code(xoffset);
        xoffset |= oc << 16;
        while xlength > 0 {
            let mut xl = xlength;
            if xl > 258 {
                if xl > 258 + BASE_MATCH_LENGTH {
                    xl = 258;
                } else {
                    xl = 258 - BASE_MATCH_LENGTH;
                }
            }
            xlength -= xl;
            xl -= BASE_MATCH_LENGTH;
            self.extra_hist[LENGTH_CODES1[xl as u8 as usize] as usize] += 1;
            self.off_hist[(oc & 31) as usize] += 1;
            self.tokens[self.n as usize] = MATCH_TYPE | ((xl as u32) << LENGTH_SHIFT) | xoffset;
            self.n += 1;
        }
    }

    #[inline]
    fn add_eob(&mut self) {
        self.tokens[self.n as usize] = END_BLOCK_MARKER as u32;
        self.extra_hist[0] += 1;
        self.n += 1;
    }

    #[inline]
    fn slice(&self) -> &[u32] {
        &self.tokens[..self.n as usize]
    }

    fn estimated_bits(&self) -> i32 {
        let mut shannon: f32 = 0.0;
        let mut bits: i32 = 0;
        let mut n_matches: i32 = 0;
        let total = (self.n as i32) + self.n_filled;
        if total > 0 {
            let inv_total = 1.0f32 / (total as f32);
            for &v in &self.lit_hist {
                if v > 0 {
                    let n = v as f32;
                    shannon += (-m_fast_log2(n * inv_total)).max(1.0).min(15.0) * n;
                }
            }
            shannon += 15.0;
            for (i, &v) in self.extra_hist[1..LITERAL_COUNT - 256].iter().enumerate() {
                if v > 0 {
                    let n = v as f32;
                    shannon += (-m_fast_log2(n * inv_total)).max(1.0).min(15.0) * n;
                    bits += (LENGTH_EXTRA_BITS[i & 31] as i32) * (v as i32);
                    n_matches += v as i32;
                }
            }
        }
        if n_matches > 0 {
            let inv_total = 1.0f32 / (n_matches as f32);
            for (i, &v) in self.off_hist[..OFFSET_CODE_COUNT].iter().enumerate() {
                if v > 0 {
                    let n = v as f32;
                    shannon += (-m_fast_log2(n * inv_total)).max(1.0).min(15.0) * n;
                    bits += (OFFSET_EXTRA_BITS[i & 31] as i32) * (v as i32);
                }
            }
        }
        (shannon as i32) + bits
    }
}

#[inline]
fn m_fast_log2(val: f32) -> f32 {
    let mut ux = val.to_bits() as i32;
    let mut log2 = (((ux >> 23) & 255) - 128) as f32;
    ux &= -0x7f80_0001_i32;
    ux = ux.wrapping_add(127 << 23);
    let uval = f32::from_bits(ux as u32);
    log2 += ((-0.34484843_f32) * uval + 2.02466578_f32) * uval - 0.67487759_f32;
    log2
}

// ------------------------------------------------------------ Huffman codegen (Go huffman_code.go)

#[derive(Clone, Copy, Default)]
struct HCode(u32);

impl HCode {
    #[inline]
    fn new(code: u16, length: u8) -> Self {
        HCode((length as u32) | ((code as u32) << 8))
    }

    #[inline]
    fn len(self) -> u8 {
        self.0 as u8
    }

    #[inline]
    fn code64(self) -> u64 {
        (self.0 >> 8) as u64
    }

    #[inline]
    fn zero(self) -> bool {
        self.0 == 0
    }
}

#[derive(Clone, Copy, Default)]
struct LiteralNode {
    literal: u16,
    freq: u16,
}

#[derive(Clone, Copy, Default)]
struct LevelInfo {
    level: i32,
    last_freq: i32,
    next_char_freq: i32,
    next_pair_freq: i32,
    needed: i32,
}

#[inline]
fn reverse_bits(x: u16, b: u8) -> u16 {
    (x << ((16u8.wrapping_sub(b)) & 15)).reverse_bits()
}

struct HuffmanEncoder {
    codes: Vec<HCode>,
    bit_count: [i32; 17],
    freqcache: [LiteralNode; LITERAL_COUNT + 1],
}

impl HuffmanEncoder {
    fn new(size: usize) -> Self {
        let cap = size.next_power_of_two();
        let mut codes = Vec::with_capacity(cap);
        codes.resize(size, HCode::default());
        HuffmanEncoder {
            codes,
            bit_count: [0; 17],
            freqcache: [LiteralNode::default(); LITERAL_COUNT + 1],
        }
    }

    fn generate_fixed_literal() -> Self {
        let mut h = Self::new(LITERAL_COUNT);
        for ch in 0..LITERAL_COUNT as u16 {
            let (bits, size) = if ch < 144 {
                (ch + 48, 8u8)
            } else if ch < 256 {
                (ch + 400 - 144, 9u8)
            } else if ch < 280 {
                (ch - 256, 7u8)
            } else {
                (ch + 192 - 280, 8u8)
            };
            h.codes[ch as usize] = HCode::new(reverse_bits(bits, size), size);
        }
        h
    }

    fn generate_fixed_offset() -> Self {
        let mut h = Self::new(OFFSET_CODE_COUNT);
        for ch in 0..OFFSET_CODE_COUNT as u16 {
            h.codes[ch as usize] = HCode::new(reverse_bits(ch, 5), 5);
        }
        h
    }

    fn generate_huff_offset() -> Self {
        let mut freq = [0u16; OFFSET_CODE_COUNT];
        freq[0] = 1;
        let mut h = Self::new(OFFSET_CODE_COUNT);
        h.generate(&freq, 15);
        h
    }

    fn bit_length(&self, freq: &[u16]) -> i32 {
        let mut total = 0i32;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                total += (f as i32) * (self.codes[i].len() as i32);
            }
        }
        total
    }

    fn can_encode_len(&self, freq: &[u16]) -> i32 {
        let mut total = 0i32;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                let code = self.codes[i];
                if code.zero() {
                    return i32::MAX;
                }
                total += (f as i32) * (code.len() as i32);
            }
        }
        total
    }

    fn bit_counts(&mut self, list_len: usize, mut max_bits: i32) -> usize {
        let n = list_len as i32;
        self.freqcache[list_len] = LiteralNode { literal: u16::MAX, freq: u16::MAX };

        if max_bits > n - 1 {
            max_bits = n - 1;
        }
        let max_bits_u = max_bits as usize;

        let mut levels = [LevelInfo::default(); MAX_BITS_LIMIT];
        let mut leaf_counts = [[0i32; MAX_BITS_LIMIT]; MAX_BITS_LIMIT];

        for level in 1..=max_bits_u {
            levels[level] = LevelInfo {
                level: level as i32,
                last_freq: self.freqcache[1].freq as i32,
                next_char_freq: self.freqcache[2].freq as i32,
                next_pair_freq: (self.freqcache[0].freq as i32) + (self.freqcache[1].freq as i32),
                needed: 0,
            };
            leaf_counts[level][level] = 2;
            if level == 1 {
                levels[level].next_pair_freq = i32::MAX;
            }
        }

        levels[max_bits_u].needed = 2 * n - 4;

        let mut level = max_bits_u;
        while level < 16 {
            if levels[level].next_pair_freq == i32::MAX && levels[level].next_char_freq == i32::MAX {
                levels[level].needed = 0;
                levels[level + 1].next_pair_freq = i32::MAX;
                level += 1;
                continue;
            }
            let prev_freq = levels[level].last_freq;
            if levels[level].next_char_freq < levels[level].next_pair_freq {
                let nc = leaf_counts[level][level] + 1;
                levels[level].last_freq = levels[level].next_char_freq;
                leaf_counts[level][level] = nc;
                let e = self.freqcache[nc as usize];
                if e.literal < u16::MAX {
                    levels[level].next_char_freq = e.freq as i32;
                } else {
                    levels[level].next_char_freq = i32::MAX;
                }
            } else {
                levels[level].last_freq = levels[level].next_pair_freq;
                let save = leaf_counts[level][level];
                leaf_counts[level] = leaf_counts[level - 1];
                leaf_counts[level][level] = save;
                levels[level - 1].needed = 2;
            }

            levels[level].needed -= 1;
            if levels[level].needed == 0 {
                if levels[level].level == max_bits {
                    break;
                }
                levels[level + 1].next_pair_freq = prev_freq + levels[level].last_freq;
                level += 1;
            } else {
                while levels[level - 1].needed > 0 {
                    level -= 1;
                }
            }
        }

        debug_assert_eq!(leaf_counts[max_bits_u][max_bits_u], n);

        let mut bits = 1usize;
        let counts = &leaf_counts[max_bits_u];
        for lvl in (1..=max_bits_u).rev() {
            self.bit_count[bits] = counts[lvl] - counts[lvl - 1];
            bits += 1;
        }
        max_bits_u + 1
    }

    fn assign_encoding_and_size(&mut self, bit_count_len: usize, mut list_end: usize) {
        let mut code: u16 = 0;
        for n in 0..bit_count_len {
            let bits = self.bit_count[n];
            code <<= 1;
            if n == 0 || bits == 0 {
                continue;
            }
            let chunk_start = list_end - (bits as usize);
            let chunk = &mut self.freqcache[chunk_start..list_end];
            chunk.sort_unstable_by_key(|x| x.literal);
            for node in chunk.iter() {
                self.codes[node.literal as usize] = HCode::new(reverse_bits(code, n as u8), n as u8);
                code = code.wrapping_add(1);
            }
            list_end = chunk_start;
        }
    }

    fn generate(&mut self, freq: &[u16], max_bits: i32) {
        let mut count = 0usize;
        for (i, &f) in freq.iter().enumerate() {
            if f != 0 {
                self.freqcache[count] = LiteralNode { literal: i as u16, freq: f };
                count += 1;
            } else {
                self.codes[i] = HCode(0);
            }
        }
        self.freqcache[count] = LiteralNode::default();

        if count <= 2 {
            for i in 0..count {
                let lit = self.freqcache[i].literal as usize;
                self.codes[lit] = HCode::new(i as u16, 1);
            }
            return;
        }
        self.freqcache[..count].sort_unstable_by_key(|a| ((a.freq as u32) << 10) + (a.literal as u32));
        let bit_count_len = self.bit_counts(count, max_bits);
        self.assign_encoding_and_size(bit_count_len, count);
    }
}

// ------------------------------------------------------------ Bit writer (Go huffman_bit_writer.go)

struct BitWriter {
    out: Vec<u8>,
    bits: u64,
    nbits: u8,
    wrote_huffman: bool,
    prev_header: i32,
    log_new_table_penalty: u32,
    literal_freq: [u16; LENGTH_CODES_START + 32],
    offset_freq: [u16; 32],
    codegen_freq: [u16; CODEGEN_CODE_COUNT],
    codegen: [u8; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
    literal_encoding: HuffmanEncoder,
    tmp_lit_encoding: HuffmanEncoder,
    offset_encoding: HuffmanEncoder,
    codegen_encoding: HuffmanEncoder,
    fixed_literal: HuffmanEncoder,
    fixed_offset: HuffmanEncoder,
    huff_offset: HuffmanEncoder,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        BitWriter {
            out: Vec::with_capacity(cap),
            bits: 0,
            nbits: 0,
            wrote_huffman: false,
            prev_header: 0,
            log_new_table_penalty: 7,
            literal_freq: [0; LENGTH_CODES_START + 32],
            offset_freq: [0; 32],
            codegen_freq: [0; CODEGEN_CODE_COUNT],
            codegen: [0; LITERAL_COUNT + OFFSET_CODE_COUNT + 1],
            literal_encoding: HuffmanEncoder::new(LITERAL_COUNT),
            tmp_lit_encoding: HuffmanEncoder::new(LITERAL_COUNT),
            offset_encoding: HuffmanEncoder::new(OFFSET_CODE_COUNT),
            codegen_encoding: HuffmanEncoder::new(CODEGEN_CODE_COUNT),
            fixed_literal: HuffmanEncoder::generate_fixed_literal(),
            fixed_offset: HuffmanEncoder::generate_fixed_offset(),
            huff_offset: HuffmanEncoder::generate_huff_offset(),
        }
    }

    #[inline]
    fn flush_bits_48(&mut self) {
        let bits = self.bits;
        self.bits >>= 48;
        self.nbits -= 48;
        let b = bits.to_le_bytes();
        self.out.extend_from_slice(&b[..6]);
    }

    #[inline]
    fn write_bits(&mut self, b: i32, nb: u8) {
        self.bits |= (b as u32 as u64) << (self.nbits & 63);
        self.nbits += nb;
        if self.nbits >= 48 {
            self.flush_bits_48();
        }
    }

    #[inline]
    fn write_code(&mut self, c: HCode) {
        self.bits |= c.code64() << (self.nbits & 63);
        self.nbits += c.len();
        if self.nbits >= 48 {
            self.flush_bits_48();
        }
    }

    fn flush(&mut self) {
        if self.prev_header > 0 {
            let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
            self.write_code(eob);
            self.prev_header = 0;
        }
        while self.nbits != 0 {
            self.out.push(self.bits as u8);
            self.bits >>= 8;
            if self.nbits > 8 {
                self.nbits -= 8;
            } else {
                self.nbits = 0;
            }
        }
        self.bits = 0;
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        debug_assert_eq!(self.nbits & 7, 0);
        while self.nbits != 0 {
            self.out.push(self.bits as u8);
            self.bits >>= 8;
            self.nbits -= 8;
        }
        self.out.extend_from_slice(bytes);
    }

    fn can_reuse(&self, t: &Tokens) -> bool {
        for (i, &v) in t.off_hist[..OFFSET_CODE_COUNT].iter().enumerate() {
            if v != 0 && self.offset_encoding.codes[i].zero() {
                return false;
            }
        }
        for (i, &v) in t.extra_hist[..LITERAL_COUNT - 256].iter().enumerate() {
            if v != 0 && self.literal_encoding.codes[256 + i].zero() {
                return false;
            }
        }
        for (i, &v) in t.lit_hist[..256].iter().enumerate() {
            if v != 0 && self.literal_encoding.codes[i].zero() {
                return false;
            }
        }
        true
    }

    fn generate_codegen(&mut self, num_literals: usize, num_offsets: usize, use_huff_offset: bool) {
        self.codegen_freq.fill(0);
        for i in 0..num_literals {
            self.codegen[i] = self.literal_encoding.codes[i].len();
        }
        let off_codes = if use_huff_offset {
            &self.huff_offset.codes
        } else {
            &self.offset_encoding.codes
        };
        for i in 0..num_offsets {
            self.codegen[num_literals + i] = off_codes[i].len();
        }
        self.codegen[num_literals + num_offsets] = BAD_CODE;

        let mut size = self.codegen[0];
        let mut count = 1usize;
        let mut out_index = 0usize;
        let mut in_index = 1usize;
        while size != BAD_CODE {
            let next_size = self.codegen[in_index];
            in_index += 1;
            if next_size == size {
                count += 1;
                continue;
            }
            if size != 0 {
                self.codegen[out_index] = size;
                out_index += 1;
                self.codegen_freq[size as usize] += 1;
                count -= 1;
                while count >= 3 {
                    let n = count.min(6);
                    self.codegen[out_index] = 16;
                    self.codegen[out_index + 1] = (n - 3) as u8;
                    out_index += 2;
                    self.codegen_freq[16] += 1;
                    count -= n;
                }
            } else {
                while count >= 11 {
                    let n = count.min(138);
                    self.codegen[out_index] = 18;
                    self.codegen[out_index + 1] = (n - 11) as u8;
                    out_index += 2;
                    self.codegen_freq[18] += 1;
                    count -= n;
                }
                if count >= 3 {
                    self.codegen[out_index] = 17;
                    self.codegen[out_index + 1] = (count - 3) as u8;
                    out_index += 2;
                    self.codegen_freq[17] += 1;
                    count = 0;
                }
            }
            while count > 0 {
                self.codegen[out_index] = size;
                out_index += 1;
                self.codegen_freq[size as usize] += 1;
                count -= 1;
            }
            size = next_size;
            count = 1;
        }
        self.codegen[out_index] = BAD_CODE;
    }

    fn codegens(&self) -> usize {
        let mut num_codegens = self.codegen_freq.len();
        while num_codegens > 4 && self.codegen_freq[CODEGEN_ORDER[num_codegens - 1]] == 0 {
            num_codegens -= 1;
        }
        num_codegens
    }

    fn header_size(&self) -> (i32, usize) {
        let num_codegens = self.codegens();
        let size = 3
            + 5
            + 5
            + 4
            + (3 * num_codegens as i32)
            + self.codegen_encoding.bit_length(&self.codegen_freq)
            + (self.codegen_freq[16] as i32) * 2
            + (self.codegen_freq[17] as i32) * 3
            + (self.codegen_freq[18] as i32) * 7;
        (size, num_codegens)
    }

    fn dynamic_reuse_size(&self) -> i32 {
        self.literal_encoding.bit_length(&self.literal_freq[..LITERAL_COUNT])
            + self.offset_encoding.bit_length(&self.offset_freq[..OFFSET_CODE_COUNT])
    }

    fn dynamic_size(&self, extra_bits: i32) -> (i32, usize) {
        let (header, num_codegens) = self.header_size();
        let size = header
            + self.literal_encoding.bit_length(&self.literal_freq[..LITERAL_COUNT])
            + self.offset_encoding.bit_length(&self.offset_freq[..OFFSET_CODE_COUNT])
            + extra_bits;
        (size, num_codegens)
    }

    fn extra_bit_size(&self) -> i32 {
        let mut total = 0i32;
        for (i, &n) in self.literal_freq[257..LITERAL_COUNT].iter().enumerate() {
            total += (n as i32) * (LENGTH_EXTRA_BITS[i & 31] as i32);
        }
        for (i, &n) in self.offset_freq[..OFFSET_CODE_COUNT].iter().enumerate() {
            total += (n as i32) * (OFFSET_EXTRA_BITS[i & 31] as i32);
        }
        total
    }

    fn fixed_size(&self, extra_bits: i32) -> i32 {
        3 + self.fixed_literal.bit_length(&self.literal_freq[..LITERAL_COUNT])
            + self.fixed_offset.bit_length(&self.offset_freq[..OFFSET_CODE_COUNT])
            + extra_bits
    }

    fn stored_size(&self, input: Option<&[u8]>) -> (i32, bool) {
        match input {
            Some(inp) if inp.len() <= MAX_STORE_BLOCK_SIZE => (((inp.len() + 5) * 8) as i32, true),
            _ => (0, false),
        }
    }

    fn write_dynamic_header(&mut self, num_literals: usize, num_offsets: usize, num_codegens: usize, is_eof: bool) {
        let first_bits = if is_eof { 5 } else { 4 };
        self.write_bits(first_bits, 3);
        self.write_bits((num_literals - 257) as i32, 5);
        self.write_bits((num_offsets - 1) as i32, 5);
        self.write_bits((num_codegens - 4) as i32, 4);

        for i in 0..num_codegens {
            let value = self.codegen_encoding.codes[CODEGEN_ORDER[i]].len() as i32;
            self.write_bits(value, 3);
        }

        let mut i = 0usize;
        loop {
            let code_word = self.codegen[i];
            i += 1;
            if code_word == BAD_CODE {
                break;
            }
            let c = self.codegen_encoding.codes[code_word as usize];
            self.write_code(c);
            match code_word {
                16 => {
                    self.write_bits(self.codegen[i] as i32, 2);
                    i += 1;
                }
                17 => {
                    self.write_bits(self.codegen[i] as i32, 3);
                    i += 1;
                }
                18 => {
                    self.write_bits(self.codegen[i] as i32, 7);
                    i += 1;
                }
                _ => {}
            }
        }
    }

    fn write_stored_header(&mut self, length: usize, is_eof: bool) {
        if self.prev_header > 0 {
            let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
            self.write_code(eob);
            self.prev_header = 0;
        }
        if length == 0 && is_eof {
            self.write_fixed_header(true);
            self.write_bits(0, 7);
            self.flush();
            return;
        }
        let flag = if is_eof { 1 } else { 0 };
        self.write_bits(flag, 3);
        self.flush();
        self.write_bits((length & 0xffff) as i32, 16);
        self.write_bits((!(length as u16)) as i32, 16);
    }

    fn write_fixed_header(&mut self, is_eof: bool) {
        if self.prev_header > 0 {
            let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
            self.write_code(eob);
            self.prev_header = 0;
        }
        let value = if is_eof { 3 } else { 2 };
        self.write_bits(value, 3);
    }

    fn index_tokens(&mut self, t: &Tokens) -> (usize, usize) {
        self.literal_freq[..256].copy_from_slice(&t.lit_hist);
        self.literal_freq[256..288].copy_from_slice(&t.extra_hist);
        self.literal_freq[288] = 0;
        self.offset_freq = t.off_hist;

        if t.n == 0 {
            return (0, 0);
        }
        let mut num_literals = self.literal_freq.len();
        while self.literal_freq[num_literals - 1] == 0 {
            num_literals -= 1;
        }
        let mut num_offsets = self.offset_freq.len();
        while num_offsets > 0 && self.offset_freq[num_offsets - 1] == 0 {
            num_offsets -= 1;
        }
        if num_offsets == 0 {
            self.offset_freq[0] = 1;
            num_offsets = 1;
        }
        (num_literals, num_offsets)
    }

    fn generate(&mut self) {
        self.literal_encoding.generate(&self.literal_freq[..LITERAL_COUNT], 15);
        self.offset_encoding.generate(&self.offset_freq[..OFFSET_CODE_COUNT], 15);
    }

    fn write_tokens(&mut self, mut tokens: &[u32], use_fixed: bool) {
        if tokens.is_empty() {
            return;
        }
        let mut defer_eob = false;
        if *tokens.last().unwrap() == END_BLOCK_MARKER as u32 {
            tokens = &tokens[..tokens.len() - 1];
            defer_eob = true;
        }
        for &t in tokens {
            if t < 256 {
                let c = if use_fixed {
                    self.fixed_literal.codes[t as usize]
                } else {
                    self.literal_encoding.codes[t as usize]
                };
                self.write_code(c);
                continue;
            }
            let length = (t >> LENGTH_SHIFT) as u8;
            let len_code = (LENGTH_CODES[length as usize] & 31) as usize;
            let c = if use_fixed {
                self.fixed_literal.codes[LENGTH_CODES_START + len_code]
            } else {
                self.literal_encoding.codes[LENGTH_CODES_START + len_code]
            };
            self.write_code(c);
            if len_code >= LENGTH_EXTRA_BITS_MIN_CODE {
                let extra_len_bits = LENGTH_EXTRA_BITS[len_code];
                let extra_len = (length - LENGTH_BASE[len_code]) as i32;
                self.write_bits(extra_len, extra_len_bits);
            }
            let offset = t & OFFSET_MASK;
            let off_code = ((offset >> 16) & 31) as usize;
            let oc = if use_fixed {
                self.fixed_offset.codes[off_code]
            } else {
                self.offset_encoding.codes[off_code]
            };
            self.write_code(oc);
            if off_code >= OFFSET_EXTRA_BITS_MIN_CODE {
                let offset_comb = OFFSET_COMBINED[off_code];
                let extra_off = (offset.wrapping_sub(offset_comb >> 8) & MATCH_OFFSET_ONLY_MASK) as i32;
                self.write_bits(extra_off, offset_comb as u8);
            }
        }
        if defer_eob {
            let eob = if use_fixed {
                self.fixed_literal.codes[END_BLOCK_MARKER]
            } else {
                self.literal_encoding.codes[END_BLOCK_MARKER]
            };
            self.write_code(eob);
        }
    }

    fn write_block_dynamic(&mut self, tokens: &mut Tokens, eof: bool, input: Option<&[u8]>, sync_in: bool) {
        let sync = sync_in || eof;
        if sync {
            tokens.add_eob();
        } else {
            tokens.extra_hist[0] = 1;
        }

        if (self.wrote_huffman || eof) && self.prev_header > 0 {
            let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
            self.write_code(eob);
            self.prev_header = 0;
            self.wrote_huffman = false;
        }

        if self.prev_header > 0 && !self.can_reuse(tokens) {
            let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
            self.write_code(eob);
            self.prev_header = 0;
        }

        let (num_literals, num_offsets) = self.index_tokens(tokens);
        let mut extra_bits = 0i32;
        let (ssize, storable) = self.stored_size(input);

        if storable || self.prev_header > 0 {
            extra_bits = self.extra_bit_size();
        }

        let mut size: i32;

        if self.prev_header > 0 {
            let mut new_size = self.prev_header + tokens.estimated_bits();
            new_size +=
                (self.literal_encoding.codes[END_BLOCK_MARKER].len() as i32) + (new_size >> self.log_new_table_penalty);

            let reuse_size = self.dynamic_reuse_size() + extra_bits;
            if new_size < reuse_size {
                let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
                self.write_code(eob);
                size = new_size;
                self.prev_header = 0;
            } else {
                size = reuse_size;
            }

            if tokens.n < MAX_PREDEFINED_TOKENS {
                let pre_size = self.fixed_size(extra_bits) + 7;
                if pre_size < size {
                    if storable && ssize <= size {
                        let inp = input.unwrap();
                        self.write_stored_header(inp.len(), eof);
                        self.write_bytes(inp);
                        return;
                    }
                    self.write_fixed_header(eof);
                    if !sync {
                        tokens.add_eob();
                    }
                    self.write_tokens(tokens.slice(), true);
                    return;
                }
            }

            if storable && ssize <= size {
                let inp = input.unwrap();
                self.write_stored_header(inp.len(), eof);
                self.write_bytes(inp);
                return;
            }
        }

        if self.prev_header == 0 {
            self.literal_freq[END_BLOCK_MARKER] = 1;
            self.generate();
            self.generate_codegen(num_literals, num_offsets, false);
            self.codegen_encoding.generate(&self.codegen_freq, 7);

            let num_codegens;
            (size, num_codegens) = self.dynamic_size(extra_bits);

            if tokens.n < MAX_PREDEFINED_TOKENS {
                let pre_size = self.fixed_size(extra_bits);
                if pre_size <= size {
                    if storable && ssize <= pre_size {
                        let inp = input.unwrap();
                        self.write_stored_header(inp.len(), eof);
                        self.write_bytes(inp);
                        return;
                    }
                    self.write_fixed_header(eof);
                    if !sync {
                        tokens.add_eob();
                    }
                    self.write_tokens(tokens.slice(), true);
                    return;
                }
            }

            if storable && ssize <= size {
                let inp = input.unwrap();
                self.write_stored_header(inp.len(), eof);
                self.write_bytes(inp);
                return;
            }

            self.write_dynamic_header(num_literals, num_offsets, num_codegens, eof);
            if !sync {
                self.prev_header = self.header_size().0;
            }
            self.wrote_huffman = false;
        }

        if sync {
            self.prev_header = 0;
        }
        self.write_tokens(tokens.slice(), false);
    }

    fn write_block_huff(&mut self, eof: bool, input: &[u8], sync: bool) {
        self.literal_freq.fill(0);
        if !self.wrote_huffman {
            self.offset_freq.fill(0);
        }

        const NUM_LITERALS: usize = END_BLOCK_MARKER + 1;
        const NUM_OFFSETS: usize = 1;
        const GUESS_HEADER_SIZE_BITS: i32 = 70 * 8;

        for &b in input {
            self.literal_freq[b as usize] += 1;
        }
        let (ssize, storable) = self.stored_size(Some(input));
        if storable && input.len() > 1024 {
            let mut abs = 0.0f64;
            let avg = (input.len() as f64) / 256.0;
            let max_v = (input.len() * 2) as f64;
            for &v in &self.literal_freq[..256] {
                let diff = (v as f64) - avg;
                abs += diff * diff;
                if abs >= max_v {
                    break;
                }
            }
            if abs < max_v {
                self.write_stored_header(input.len(), eof);
                self.write_bytes(input);
                return;
            }
        }
        self.literal_freq[END_BLOCK_MARKER] = 1;
        self.tmp_lit_encoding.generate(&self.literal_freq[..NUM_LITERALS], 15);
        let mut est_bits = self.tmp_lit_encoding.can_encode_len(&self.literal_freq[..NUM_LITERALS]);
        if est_bits < i32::MAX {
            est_bits += self.prev_header;
            if self.prev_header == 0 {
                est_bits += GUESS_HEADER_SIZE_BITS;
            }
            est_bits += est_bits >> self.log_new_table_penalty;
        }

        if storable && ssize <= est_bits {
            self.write_stored_header(input.len(), eof);
            self.write_bytes(input);
            return;
        }

        if self.prev_header > 0 {
            let reuse_size = self.literal_encoding.can_encode_len(&self.literal_freq[..256]);
            if est_bits < reuse_size {
                let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
                self.write_code(eob);
                self.prev_header = 0;
            }
        }

        if self.prev_header == 0 {
            std::mem::swap(&mut self.literal_encoding, &mut self.tmp_lit_encoding);
            self.generate_codegen(NUM_LITERALS, NUM_OFFSETS, true);
            self.codegen_encoding.generate(&self.codegen_freq, 7);
            let num_codegens = self.codegens();

            self.write_dynamic_header(NUM_LITERALS, NUM_OFFSETS, num_codegens, eof);
            self.wrote_huffman = true;
            self.prev_header = self.header_size().0;
        }

        for &t in input {
            let c = self.literal_encoding.codes[t as usize];
            self.write_code(c);
        }

        if eof || sync {
            let eob = self.literal_encoding.codes[END_BLOCK_MARKER];
            self.write_code(eob);
            self.prev_header = 0;
            self.wrote_huffman = false;
        }
    }
}

// ------------------------------------------------------------ Fast Level-6 encoder (Go level6.go + deflatefast.go)

#[derive(Clone, Copy, Default)]
struct TableEntry {
    offset: i32,
}

#[derive(Clone, Copy, Default)]
struct TableEntryPrev {
    cur: TableEntry,
    prev: TableEntry,
}

struct FastEncL6 {
    hist: Vec<u8>,
    cur: i32,
    table: Vec<TableEntry>,
    b_table: Vec<TableEntryPrev>,
}

impl FastEncL6 {
    fn new() -> Self {
        FastEncL6 {
            hist: Vec::new(),
            cur: MAX_STORE_BLOCK_SIZE as i32,
            table: vec![TableEntry::default(); TABLE_SIZE],
            b_table: vec![TableEntryPrev::default(); TABLE_SIZE],
        }
    }

    fn reset(&mut self) {
        if self.hist.capacity() < ALLOC_HISTORY {
            self.hist = Vec::with_capacity(ALLOC_HISTORY);
        }
        if self.cur <= BUFFER_RESET {
            self.cur += MAX_MATCH_OFFSET + (self.hist.len() as i32);
        }
        self.hist.clear();
    }

    fn add_block(&mut self, src: &[u8]) -> i32 {
        if self.hist.len() + src.len() > ALLOC_HISTORY {
            if self.hist.capacity() == 0 {
                self.hist = Vec::with_capacity(ALLOC_HISTORY);
            } else {
                let max_off = MAX_MATCH_OFFSET as usize;
                let offset = self.hist.len() - max_off;
                self.hist.copy_within(offset..offset + max_off, 0);
                self.cur += offset as i32;
                self.hist.truncate(max_off);
            }
        } else if self.hist.capacity() == 0 {
            self.hist = Vec::with_capacity(ALLOC_HISTORY);
        }
        let s = self.hist.len() as i32;
        self.hist.extend_from_slice(src);
        s
    }

    #[inline]
    fn match_len_limited(s: i32, t: i32, src: &[u8]) -> i32 {
        let su = s as usize;
        let tu = t as usize;
        let end = (su + MAX_MATCH_LENGTH - 4).min(src.len());
        match_len(&src[su..end], &src[tu..]) as i32
    }

    #[inline]
    fn match_len_long(s: i32, t: i32, src: &[u8]) -> i32 {
        match_len(&src[s as usize..], &src[t as usize..]) as i32
    }

    fn encode(&mut self, dst: &mut Tokens, src_in: &[u8]) {
        const INPUT_MARGIN: i32 = 12 - 1;
        const MIN_NON_LITERAL_BLOCK_SIZE: usize = 1 + 1 + (INPUT_MARGIN as usize);

        while self.cur >= BUFFER_RESET {
            if self.hist.is_empty() {
                self.table.fill(TableEntry::default());
                self.b_table.fill(TableEntryPrev::default());
                self.cur = MAX_MATCH_OFFSET;
                break;
            }
            let min_off = self.cur + (self.hist.len() as i32) - MAX_MATCH_OFFSET;
            for entry in self.table.iter_mut() {
                let v = entry.offset;
                entry.offset = if v <= min_off { 0 } else { v - self.cur + MAX_MATCH_OFFSET };
            }
            for entry in self.b_table.iter_mut() {
                if entry.cur.offset <= min_off {
                    entry.cur.offset = 0;
                    entry.prev.offset = 0;
                } else {
                    entry.cur.offset = entry.cur.offset - self.cur + MAX_MATCH_OFFSET;
                    if entry.prev.offset <= min_off {
                        entry.prev.offset = 0;
                    } else {
                        entry.prev.offset = entry.prev.offset - self.cur + MAX_MATCH_OFFSET;
                    }
                }
            }
            self.cur = MAX_MATCH_OFFSET;
        }

        let mut s = self.add_block(src_in);

        if src_in.len() < MIN_NON_LITERAL_BLOCK_SIZE {
            dst.n = src_in.len() as u16;
            return;
        }

        let src = self.hist.as_slice();
        let mut next_emit = s;
        let s_limit = (src.len() as i32) - INPUT_MARGIN;

        let mut cv = load_le64(src, s);
        let mut repeat: i32 = 1;

        'outer: loop {
            const SKIP_LOG: u32 = 7;
            const DO_EVERY: i32 = 1;

            let mut next_s = s;
            let mut l: i32 = 0;
            let mut t: i32;

            loop {
                let mut next_hash_s = hash_short(cv);
                let mut next_hash_l = hash_long(cv);
                s = next_s;
                next_s = s + DO_EVERY + ((s - next_emit) >> SKIP_LOG);
                if next_s > s_limit {
                    break 'outer;
                }
                let s_candidate = self.table[next_hash_s];
                let mut l_candidate = self.b_table[next_hash_l];
                let next = load_le64(src, next_s);
                let entry = TableEntry { offset: s + self.cur };
                self.table[next_hash_s] = entry;
                {
                    let e_long = &mut self.b_table[next_hash_l];
                    e_long.prev = e_long.cur;
                    e_long.cur = entry;
                }

                next_hash_s = hash_short(next);
                next_hash_l = hash_long(next);

                t = l_candidate.cur.offset - self.cur;
                if s - t < MAX_MATCH_OFFSET {
                    if (cv as u32) == load_le32(src, t) {
                        let next_entry = TableEntry { offset: next_s + self.cur };
                        self.table[next_hash_s] = next_entry;
                        {
                            let e_long = &mut self.b_table[next_hash_l];
                            e_long.prev = e_long.cur;
                            e_long.cur = next_entry;
                        }
                        let t2 = l_candidate.prev.offset - self.cur;
                        if s - t2 < MAX_MATCH_OFFSET && (cv as u32) == load_le32(src, t2) {
                            l = Self::match_len_limited(s + 4, t + 4, src) + 4;
                            let ml1 = Self::match_len_limited(s + 4, t2 + 4, src) + 4;
                            if ml1 > l {
                                t = t2;
                                l = ml1;
                                break;
                            }
                        }
                        break;
                    }
                    t = l_candidate.prev.offset - self.cur;
                    if s - t < MAX_MATCH_OFFSET && (cv as u32) == load_le32(src, t) {
                        let next_entry = TableEntry { offset: next_s + self.cur };
                        self.table[next_hash_s] = next_entry;
                        {
                            let e_long = &mut self.b_table[next_hash_l];
                            e_long.prev = e_long.cur;
                            e_long.cur = next_entry;
                        }
                        break;
                    }
                }

                t = s_candidate.offset - self.cur;
                if s - t < MAX_MATCH_OFFSET && (cv as u32) == load_le32(src, t) {
                    l = Self::match_len_limited(s + 4, t + 4, src) + 4;
                    l_candidate = self.b_table[next_hash_l];

                    let next_entry = TableEntry { offset: next_s + self.cur };
                    self.table[next_hash_s] = next_entry;
                    {
                        let e_long = &mut self.b_table[next_hash_l];
                        e_long.prev = e_long.cur;
                        e_long.cur = next_entry;
                    }

                    const REP_OFF: i32 = 1;
                    let mut t2 = s - repeat + REP_OFF;
                    if load_le32(src, t2) == ((cv >> (8 * REP_OFF)) as u32) {
                        let ml = Self::match_len_limited(s + 4 + REP_OFF, t2 + 4, src) + 4;
                        if ml > l {
                            t = t2;
                            l = ml;
                            s += REP_OFF;
                            break;
                        }
                    }

                    t2 = l_candidate.cur.offset - self.cur;
                    if next_s - t2 < MAX_MATCH_OFFSET {
                        if load_le32(src, t2) == (next as u32) {
                            let ml = Self::match_len_limited(next_s + 4, t2 + 4, src) + 4;
                            if ml > l {
                                t = t2;
                                s = next_s;
                                l = ml;
                            }
                        }
                        t2 = l_candidate.prev.offset - self.cur;
                        if next_s - t2 < MAX_MATCH_OFFSET && load_le32(src, t2) == (next as u32) {
                            let ml = Self::match_len_limited(next_s + 4, t2 + 4, src) + 4;
                            if ml > l {
                                t = t2;
                                s = next_s;
                                l = ml;
                                break;
                            }
                        }
                    }
                    break;
                }
                cv = next;
            }

            if l == 0 {
                l = Self::match_len_long(s + 4, t + 4, src) + 4;
            } else if l == MAX_MATCH_LENGTH as i32 {
                l += Self::match_len_long(s + l, t + l, src);
            }

            let s_at = s + l;
            if s_at < s_limit {
                const SKIP_BEGINNING: i32 = 2;
                let e_long = self.b_table[hash_long(load_le64(src, s_at))];
                let mut t2 = e_long.cur.offset - self.cur - l + SKIP_BEGINNING;
                let s2 = s + SKIP_BEGINNING;
                let off = s2 - t2;
                if off < MAX_MATCH_OFFSET {
                    if off > 0 && t2 >= 0 {
                        let l2 = Self::match_len_long(s2, t2, src);
                        if l2 > l {
                            t = t2;
                            l = l2;
                            s = s2;
                        }
                    }
                    t2 = e_long.prev.offset - self.cur - l + SKIP_BEGINNING;
                    let off2 = s2 - t2;
                    if off2 > 0 && off2 < MAX_MATCH_OFFSET && t2 >= 0 {
                        let l2 = Self::match_len_long(s2, t2, src);
                        if l2 > l {
                            t = t2;
                            l = l2;
                            s = s2;
                        }
                    }
                }
            }

            while t > 0 && s > next_emit && src[(t - 1) as usize] == src[(s - 1) as usize] {
                s -= 1;
                t -= 1;
                l += 1;
            }
            if next_emit < s {
                dst.emit_literals(&src[next_emit as usize..s as usize]);
            }

            dst.add_match_long(l, (s - t - BASE_MATCH_OFFSET) as u32);
            repeat = s - t;
            s += l;
            next_emit = s;
            if next_s >= s {
                s = next_s + 1;
            }

            if s >= s_limit {
                let mut i = next_s + 1;
                let end = (src.len() as i32) - 8;
                while i < end {
                    let cv2 = load_le64(src, i);
                    let ent = TableEntry { offset: i + self.cur };
                    self.table[hash_short(cv2)] = ent;
                    let e_long = &mut self.b_table[hash_long(cv2)];
                    e_long.prev = e_long.cur;
                    e_long.cur = ent;
                    i += 2;
                }
                break 'outer;
            }

            let mut i = next_s + 1;
            while i < s - 1 {
                let cv2 = load_le64(src, i);
                let t_ent = TableEntry { offset: i + self.cur };
                let t2_ent = TableEntry { offset: t_ent.offset + 1 };
                let hl1 = hash_long(cv2);
                let hl2 = hash_long(cv2 >> 8);
                self.table[hash_short(cv2)] = t_ent;
                {
                    let e_long = &mut self.b_table[hl1];
                    e_long.prev = e_long.cur;
                    e_long.cur = t_ent;
                }
                {
                    let e_long2 = &mut self.b_table[hl2];
                    e_long2.prev = e_long2.cur;
                    e_long2.cur = t2_ent;
                }
                i += 2;
            }
            cv = load_le64(src, s);
        }

        if (next_emit as usize) < src.len() {
            if dst.n == 0 {
                return;
            }
            dst.emit_literals(&src[next_emit as usize..]);
        }
    }
}

// ------------------------------------------------------------ Compressor driver (Go deflate.go)

struct Compressor {
    w: BitWriter,
    window: Vec<u8>,
    window_end: usize,
    tokens: Tokens,
    fast: FastEncL6,
    sync: bool,
}

impl Compressor {
    fn new(cap: usize) -> Self {
        Compressor {
            w: BitWriter::new(cap),
            window: vec![0u8; MAX_STORE_BLOCK_SIZE],
            window_end: 0,
            tokens: Tokens::new(),
            fast: FastEncL6::new(),
            sync: false,
        }
    }

    fn write_stored_block(&mut self, len: usize) {
        self.w.write_stored_header(len, false);
        self.w.write_bytes(&self.window[..len]);
    }

    fn deflate_fast(&mut self) {
        if self.window_end < self.window.len() {
            if !self.sync {
                return;
            }
            if self.window_end < 128 {
                if self.window_end == 0 {
                    return;
                }
                if self.window_end <= 32 {
                    self.write_stored_block(self.window_end);
                } else {
                    self.w.write_block_huff(false, &self.window[..self.window_end], true);
                }
                self.tokens.reset();
                self.window_end = 0;
                self.fast.reset();
                return;
            }
        }

        self.fast.encode(&mut self.tokens, &self.window[..self.window_end]);
        if self.tokens.n == 0 {
            self.write_stored_block(self.window_end);
        } else if (self.tokens.n as usize) > self.window_end - (self.window_end >> 4) {
            self.w.write_block_huff(false, &self.window[..self.window_end], self.sync);
        } else {
            self.w.write_block_dynamic(
                &mut self.tokens,
                false,
                Some(&self.window[..self.window_end]),
                self.sync,
            );
        }
        self.tokens.reset();
        self.window_end = 0;
    }

    fn fill_block(&mut self, b: &[u8]) -> usize {
        let n = b.len().min(self.window.len() - self.window_end);
        self.window[self.window_end..self.window_end + n].copy_from_slice(&b[..n]);
        self.window_end += n;
        n
    }

    fn write(&mut self, mut b: &[u8]) {
        while !b.is_empty() {
            if self.window_end == self.window.len() || self.sync {
                self.deflate_fast();
            }
            let n = self.fill_block(b);
            b = &b[n..];
        }
    }

    fn close(mut self) -> Vec<u8> {
        self.sync = true;
        self.deflate_fast();
        self.w.write_stored_header(0, true);
        self.w.flush();
        self.w.out
    }
}

/// Compress `data` using Go 1.27+/1.28's `compress/flate` DefaultCompression (level 6 / `fastEncL6`).
pub fn deflate(data: &[u8], _level: u32) -> Vec<u8> {
    let mut c = Compressor::new(data.len() / 3 + 32);
    c.write(data);
    c.close()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn roundtrips_various_sizes() {
        for n in [0usize, 1, 10, 32, 33, 100, 127, 128, 1000, 65535, 65536, 70_000, 200_000] {
            let data: Vec<u8> = (0..n).map(|i| ((i * 31 + (i >> 4)) & 0xff) as u8).collect();
            let comp = deflate(&data, 6);
            let mut dec = Vec::new();
            flate2::read::DeflateDecoder::new(&comp[..]).read_to_end(&mut dec).unwrap();
            assert_eq!(dec, data, "size {n}");
        }
    }
}
