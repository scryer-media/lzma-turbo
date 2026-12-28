use super::DICTIONARY;
use super::range;
const TABLE: usize = 1 << 17;
const STEP: usize = 64;
fn key(d: &[u8], i: usize) -> usize {
    let v = u64::from_le_bytes(d[i..i + 8].try_into().unwrap());
    (v.wrapping_mul(0x9e3779b185ebca87) >> 47) as usize
}
fn extend(d: &[u8], i: usize, j: usize) -> usize {
    let (a, b) = (&d[i..], &d[j..]);
    let mut len = 0;
    while a.len() - len >= 4096 && a[len..len + 4096] == b[len..len + 4096] {
        len += 4096
    }
    while a.len() - len >= 16 && a[len..len + 16] == b[len..len + 16] {
        len += 16
    }
    while len < a.len() && a[len] == b[len] {
        len += 1
    }
    len
}
// Incompressible-looking gaps can use uncompressed LZMA2 packets. A skewed
// byte distribution hands the entire job back to the normal match finder.
fn flat(v: &[u8]) -> bool {
    if v.len() <= 256 {
        return true;
    }
    let sample = &v[..v.len().min(4096)];
    let mut counts = [0u16; 256];
    for &c in sample {
        counts[c as usize] += 1
    }
    let q = counts
        .iter()
        .map(|&x| (x as usize) * (x as usize))
        .sum::<usize>();
    q < sample.len() * 2 + sample.len() * sample.len() / 230
}
// Only the grid is hashed. Verify every candidate byte against the input
// before emitting a distance. Offsets include the read-only history prefix.
pub fn scan(
    d: &[u8],
    start: usize,
    runs: &mut Vec<(usize, usize, usize)>,
    idx: &mut Vec<u32>,
) -> bool {
    let n = d.len() - start;
    if n < 64 && start == 0 {
        return false;
    }
    idx.resize(TABLE, 0);
    idx.fill(0);
    runs.clear();
    let mut prev = start;
    let mut indexed = 0;
    let mut p = start;
    let mut savings = 0;
    let mut last = 1;
    while p + 32 <= d.len() {
        while indexed < p {
            idx[key(d, indexed)] = (indexed + 1) as u32;
            indexed += STEP;
        }
        let mut best = 0;
        let mut dist = 0;
        let candidate = idx[key(d, p)].wrapping_sub(1) as usize;
        for j in [p.wrapping_sub(last), p.wrapping_sub(1), candidate] {
            if j >= p || p - j > DICTIONARY || d[p..p + 16] != d[j..j + 16] {
                continue;
            }
            let len = extend(d, p, j);
            if len > best {
                best = len;
                dist = p - j
            }
            if len >= 4096 {
                break;
            }
        }
        // Probe every byte alignment periodically for non-aligned repeats.
        if best < 32 && p.is_multiple_of(4096) {
            for q in p + 1..(p + STEP).min(d.len() - 31) {
                let j = idx[key(d, q)].wrapping_sub(1) as usize;
                if j < q && q - j <= DICTIONARY && d[q..q + 32] == d[j..j + 32] {
                    p = q;
                    best = extend(d, p, j);
                    dist = p - j;
                    break;
                }
            }
        }
        if best < 32 {
            p += STEP;
            continue;
        }
        let mut begin = p;
        while begin > prev && begin > dist && d[begin - 1] == d[begin - dist - 1] {
            begin -= 1
        }
        if !flat(&d[prev..begin]) {
            return false;
        }
        let end = p + best;
        if runs.len() >= n / 512 + 8 {
            return false;
        }
        runs.push((begin, end, dist));
        savings += end - begin;
        prev = end;
        last = dist;
        p = end.next_multiple_of(STEP);
    }
    if savings < n * 3 / 4 || !flat(&d[prev..]) {
        return false;
    }
    true
}
pub fn emit(
    rc: &mut range::Pack,
    d: &[u8],
    start: usize,
    runs: &[(usize, usize, usize)],
    out: &mut Vec<u8>,
) {
    rc.rebase(start);
    for &(begin, end, dist) in runs {
        rc.gap(d, begin, out);
        rc.repeat(dist, end, out);
    }
    rc.gap(d, d.len(), out);
}
