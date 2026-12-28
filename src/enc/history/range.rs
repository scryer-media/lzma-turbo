// LZMA2 packets with lc=lp=pb=0. A probability reset never needs to
// clear the dictionary when the preceding bytes are present in the stream.
struct Range {
    base: u64,
    span: u32,
    cache: u8,
    pending: usize,
    bytes: Vec<u8>,
}
impl Range {
    fn new() -> Self {
        Self {
            base: 0,
            span: u32::MAX,
            cache: 0,
            pending: 1,
            bytes: Vec::with_capacity(4096),
        }
    }
    #[inline(always)]
    fn shift(&mut self) {
        let lo = self.base as u32;
        let carry = (self.base >> 32) as u8;
        if lo < 0xff000000 || carry != 0 {
            self.bytes.push(self.cache.wrapping_add(carry));
            if self.pending > 1 {
                self.bytes.resize(
                    self.bytes.len() + self.pending - 1,
                    255u8.wrapping_add(carry),
                )
            }
            self.cache = (lo >> 24) as u8;
            self.pending = 0;
        }
        self.pending += 1;
        self.base = (lo << 8) as u64;
    }
    #[inline(always)]
    fn norm(&mut self) {
        if self.span < 1 << 24 {
            self.span <<= 8;
            self.shift()
        }
    }
    #[inline(always)]
    fn bit(&mut self, prob: &mut u16, one: bool) {
        let part = (self.span >> 11) * (*prob as u32);
        if one {
            self.base += part as u64;
            self.span -= part;
            *prob -= *prob >> 5
        } else {
            self.span = part;
            *prob += (2048 - *prob) >> 5
        }
        self.norm();
    }
    fn tree(&mut self, probs: &mut [u16], bits: usize, n: usize) {
        let mut node = 1;
        for i in (0..bits).rev() {
            let b = (n >> i) & 1;
            self.bit(&mut probs[node], b != 0);
            node = node * 2 + b
        }
    }
    fn reverse(&mut self, probs: &mut [u16], bits: usize, n: usize) {
        let mut node = 1;
        for i in 0..bits {
            let b = (n >> i) & 1;
            self.bit(&mut probs[node], b != 0);
            node = node * 2 + b
        }
    }
    fn distance(&mut self, m: &mut Model, len: usize, d: usize) {
        let v = d - 1;

        let slot = if v < 4 {
            v
        } else {
            let top = v.ilog2() as usize;
            top * 2 + ((v >> (top - 1)) & 1)
        };
        self.tree(&mut m.slot[(len - 2).min(3)], 6, slot);
        if slot >= 4 {
            let bits = (slot >> 1) - 1;
            if slot < 14 {
                self.reverse(&mut m.tail[slot - 4], bits, v)
            } else {
                for i in (4..bits).rev() {
                    self.span >>= 1;
                    if (v >> i) & 1 != 0 {
                        self.base += self.span as u64
                    }
                    self.norm()
                }
                self.reverse(&mut m.align, 4, v);
            }
        }
    }
    #[inline(always)]
    fn length(&mut self, model: &mut [u16; 274], len: usize) {
        self.bit(&mut model[0], len >= 10);
        if len < 10 {
            self.tree(&mut model[2..10], 3, len - 2);
            return;
        }
        self.bit(&mut model[1], len >= 18);
        if len < 18 {
            self.tree(&mut model[10..18], 3, len - 10);
            return;
        }
        if len == 273 {
            for j in [1, 3, 7, 15, 31, 63, 127, 255] {
                self.bit(&mut model[18 + j], true)
            }
        } else {
            self.tree(&mut model[18..], 8, len - 18)
        }
    }
}
struct Model {
    state: usize,
    dist: usize,
    ism: [u16; 12],
    rep: [u16; 12],
    g0: [u16; 12],
    long: [u16; 12],
    len: [[u16; 274]; 2],
    slot: [[u16; 64]; 4],
    tail: [[u16; 32]; 10],
    align: [u16; 16],
    lit: [u16; 768],
}
impl Model {
    fn new() -> Self {
        Self {
            state: 0,
            dist: 1,
            ism: [1024; 12],
            rep: [1024; 12],
            g0: [1024; 12],
            long: [1024; 12],
            len: [[1024; 274]; 2],
            slot: [[1024; 64]; 4],
            tail: [[1024; 32]; 10],
            align: [1024; 16],
            lit: [1024; 768],
        }
    }
    fn literal(&mut self, r: &mut Range, data: &[u8], pos: usize) {
        let s = self.state;
        r.bit(&mut self.ism[s], false);
        let mut matched = s >= 7;
        let prev = if matched { data[pos - self.dist] } else { 0 };
        let mut node = 1;
        for i in (0..8).rev() {
            let b = (data[pos] >> i) & 1;
            let m = (prev >> i) & 1;
            let k = if matched {
                node + 256 * (1 + m as usize)
            } else {
                node
            };
            r.bit(&mut self.lit[k], b != 0);
            node = node * 2 + b as usize;
            matched &= b == m;
        }
        self.state = match s {
            0..=3 => 0,
            4..=9 => s - 3,
            _ => s - 6,
        };
    }
    #[inline(always)]
    fn copy(&mut self, r: &mut Range, d: usize, len: usize) {
        let s = self.state;
        r.bit(&mut self.ism[s], true);
        r.bit(&mut self.rep[s], d == self.dist);
        if d == self.dist {
            r.bit(&mut self.g0[s], false);
            r.bit(&mut self.long[s], true);
            r.length(&mut self.len[1], len);
            self.state = if s < 7 { 8 } else { 11 };
        } else {
            r.length(&mut self.len[0], len);
            r.distance(self, len, d);
            self.dist = d;
            self.state = if s < 7 { 7 } else { 10 };
        }
    }
}
pub struct Pack {
    m: Model,
    r: Range,
    begin: usize,
    at: usize,
    init: bool,
}
impl Pack {
    pub fn new(at: usize) -> Self {
        Self {
            m: Model::new(),
            r: Range::new(),
            begin: at,
            at,
            init: true,
        }
    }
    fn finish(&mut self, out: &mut Vec<u8>) {
        if self.begin == self.at {
            return;
        }
        for _ in 0..5 {
            self.r.shift()
        }
        let sz = self.r.bytes.len();
        debug_assert!((1..=65536).contains(&sz));
        let n = self.at - self.begin - 1;
        let tag = if self.begin == 0 {
            224
        } else if self.init {
            192
        } else {
            128
        };
        out.push(tag | ((n >> 16) as u8));
        out.extend((n as u16).to_be_bytes());
        out.extend(((sz - 1) as u16).to_be_bytes());
        if self.init {
            out.push(0)
        }
        out.append(&mut self.r.bytes);
        let buf = std::mem::take(&mut self.r.bytes);
        self.r = Range {
            base: 0,
            span: u32::MAX,
            cache: 0,
            pending: 1,
            bytes: buf,
        };
        self.init = false;
        self.begin = self.at;
    }
    // Leave space for a worst-case symbol plus range-coder termination.
    fn room(&mut self, out: &mut Vec<u8>) {
        if self.r.bytes.len() + self.r.pending > 65472 || self.at - self.begin > (1 << 21) - 273 {
            self.finish(out)
        }
    }
    pub fn gap(&mut self, data: &[u8], end: usize, out: &mut Vec<u8>) {
        if end - self.at > 256 {
            self.finish(out);
            for v in data[self.at..end].chunks(65536) {
                out.push(if self.at == 0 { 1 } else { 2 });
                out.extend(((v.len() - 1) as u16).to_be_bytes());
                out.extend_from_slice(v);
                self.at += v.len();
            }
            self.begin = self.at;
            self.m = Model::new();
            self.init = true;
        } else {
            while self.at < end {
                self.room(out);
                self.m.literal(&mut self.r, data, self.at);
                self.at += 1
            }
        }
    }
    pub fn repeat(&mut self, d: usize, end: usize, out: &mut Vec<u8>) {
        while self.at < end {
            self.room(out);
            let rem = end - self.at;
            let n = if rem == 274 { 272 } else { rem.min(273) };
            self.m.copy(&mut self.r, d, n);
            self.at += n;
        }
    }
    // Keep the unfinished packet (at most 2 MiB) and move both cursors
    // into the next block's 4 MiB lookback window.
    pub fn rebase(&mut self, at: usize) {
        self.begin = at - (self.at - self.begin);
        self.at = at
    }
    pub fn close(mut self, out: &mut Vec<u8>) {
        self.finish(out)
    }
}
