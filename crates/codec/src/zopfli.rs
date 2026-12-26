//! Pure-Rust optimal high-effort `Deflate` (`RFC 1951`) and `Zlib` (`RFC 1950`) encoder (`E-28`).
//!
//! Uses iterative `LZ77` dynamic-programming shortest-path parsing with dynamic Huffman code-length
//! cost feedback (via Package-Merge length-limited Huffman trees) and adaptive block splitting.
//! Output is 100% compatible with standard `FlateDecode` decoders and achieves smaller sizes than
//! greedy `Flate` on repetitive PDF streams.

/// Maximum sliding-window distance permitted by `RFC 1951`.
const MAX_DIST: usize = 32_768;

/// Minimum `LZ77` match length permitted by `RFC 1951`.
const MIN_LEN: usize = 3;

/// Maximum `LZ77` match length permitted by `RFC 1951`.
const MAX_LEN: usize = 258;

/// Number of literal/length alphabet symbols (`0..=285`).
const NUM_LITLEN: usize = 286;

/// Number of distance alphabet symbols (`0..=29`).
const NUM_DIST: usize = 30;

/// Number of code-length alphabet symbols (`0..=18`).
const NUM_CL: usize = 19;

/// Hash table size (power of two) for 3-byte match chain lookup.
const HASH_SIZE: usize = 1 << 15;
const HASH_MASK: usize = HASH_SIZE - 1;

/// Maximum hash-chain steps examined per input position.
const MAX_CHAIN: usize = 256;

/// Maximum input bytes processed in a single DP block before splitting.
const MAX_BLOCK_INPUT: usize = 65_536;

/// Minimum block size worth attempting adaptive statistical splitting on.
const MIN_SPLIT_BLOCK: usize = 4_096;

/// `RFC 1951` base lengths for symbols `257..=285`.
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];

/// `RFC 1951` extra bits for length symbols `257..=285`.
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// `RFC 1951` base distances for symbols `0..=29`.
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

/// `RFC 1951` extra bits for distance symbols `0..=29`.
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// `RFC 1951` transmission order of code-length alphabet code lengths.
const CL_ORDER: [usize; NUM_CL] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Compresses `input` into a raw `RFC 1951` `Deflate` stream using iterative optimal `LZ77`
/// shortest-path parsing, `Package-Merge` length-limited dynamic Huffman coding, and adaptive
/// block splitting.
///
/// Higher `iterations` values spend more effort refining symbol cost models (clamped to `1..=50`).
#[must_use]
pub fn encode_deflate_optimal(input: &[u8], iterations: usize) -> Vec<u8> {
    let iters = iterations.clamp(1, 50);
    let mut writer = BitWriter::new();

    if input.is_empty() {
        // Final fixed-Huffman block containing only end-of-block (symbol 256, 7 zero bits).
        writer.write_bits(1, 1); // BFINAL = 1
        writer.write_bits(1, 2); // BTYPE = 01 (fixed)
        writer.write_huffman(0, 7); // symbol 256
        return writer.finish();
    }

    let boundaries = choose_block_boundaries(input);
    let last_idx = boundaries.len().saturating_sub(2);

    for (block_idx, window) in boundaries.windows(2).enumerate() {
        let start = window[0];
        let end = window[1];
        let is_final = block_idx == last_idx;
        encode_block(&mut writer, input, start, end, is_final, iters);
    }

    writer.finish()
}

/// Compresses `input` into an `RFC 1950` `Zlib`-wrapped stream suitable for PDF `FlateDecode`.
///
/// Uses [`encode_deflate_optimal`] for the `Deflate` payload and appends the big-endian `Adler-32`
/// checksum.
#[must_use]
pub fn encode_zlib_optimal(input: &[u8], iterations: usize) -> Vec<u8> {
    let deflate = encode_deflate_optimal(input, iterations);
    let mut out = Vec::with_capacity(deflate.len() + 6);
    // CMF = 0x78 (deflate, 32 KiB window), FLG = 0xDA (FLEVEL=3 maximum, check bits satisfy % 31 == 0).
    out.push(0x78);
    out.push(0xDA);
    out.extend_from_slice(&deflate);
    out.extend_from_slice(&adler32(input).to_be_bytes());
    out
}

/// Computes the `RFC 1950` `Adler-32` checksum of `data`.
fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut s1 = 1_u32;
    let mut s2 = 0_u32;
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            s1 += u32::from(byte);
            s2 += s1;
        }
        s1 %= MOD_ADLER;
        s2 %= MOD_ADLER;
    }
    (s2 << 16) | s1
}

/// One `LZ77` token emitted by shortest-path parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    Literal(u8),
    Match { len: u16, dist: u16 },
}

/// Per-symbol bit cost estimate driving `LZ77` DP shortest-path parsing.
#[derive(Clone)]
struct CostModel {
    litlen: [f64; NUM_LITLEN],
    dist: [f64; NUM_DIST],
}

impl CostModel {
    /// Builds a cost model from observed symbol frequencies using Shannon entropy.
    fn from_freqs(litlen_freq: &[u32; NUM_LITLEN], dist_freq: &[u32; NUM_DIST]) -> Self {
        let litlen_total: u64 = litlen_freq.iter().map(|&c| u64::from(c)).sum();
        let dist_total: u64 = dist_freq.iter().map(|&c| u64::from(c)).sum();
        let litlen_inv = if litlen_total > 0 {
            litlen_total as f64
        } else {
            1.0
        };
        let dist_inv = if dist_total > 0 {
            dist_total as f64
        } else {
            1.0
        };
        let max_lit = (litlen_inv.log2() + 1.0).clamp(8.0, 15.0);
        let max_dist = (dist_inv.log2() + 1.0).clamp(5.0, 15.0);

        let mut litlen = [max_lit; NUM_LITLEN];
        for (sym, &cnt) in litlen_freq.iter().enumerate() {
            if cnt > 0 {
                litlen[sym] = (litlen_inv / f64::from(cnt)).log2().clamp(1.0, 15.0);
            }
        }
        let mut dist = [max_dist; NUM_DIST];
        for (sym, &cnt) in dist_freq.iter().enumerate() {
            if cnt > 0 {
                dist[sym] = (dist_inv / f64::from(cnt)).log2().clamp(1.0, 15.0);
            }
        }
        Self { litlen, dist }
    }

    /// Builds a cost model from exact Package-Merge Huffman bit lengths blended with entropy.
    fn from_lengths(litlen_len: &[u8; NUM_LITLEN], dist_len: &[u8; NUM_DIST]) -> Self {
        let mut litlen = [15.0; NUM_LITLEN];
        for (i, &l) in litlen_len.iter().enumerate() {
            if l > 0 {
                litlen[i] = f64::from(l);
            }
        }
        let mut dist = [15.0; NUM_DIST];
        for (i, &l) in dist_len.iter().enumerate() {
            if l > 0 {
                dist[i] = f64::from(l);
            }
        }
        Self { litlen, dist }
    }
}

/// Chooses block boundaries across `input`, combining coarse chunking with adaptive statistical
/// splitting where symbol distributions shift significantly.
fn choose_block_boundaries(input: &[u8]) -> Vec<usize> {
    let n = input.len();
    let mut boundaries = vec![0_usize];
    let mut pos = 0_usize;

    while pos < n {
        let chunk_end = (pos + MAX_BLOCK_INPUT).min(n);
        collect_adaptive_splits(input, pos, chunk_end, &mut boundaries, 0);
        boundaries.push(chunk_end);
        pos = chunk_end;
    }

    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
}

/// Recursively tests whether splitting `input[start..end]` reduces estimated compressed bit cost.
fn collect_adaptive_splits(
    input: &[u8],
    start: usize,
    end: usize,
    out: &mut Vec<usize>,
    depth: usize,
) {
    let len = end.saturating_sub(start);
    if depth >= 3 || len < MIN_SPLIT_BLOCK * 2 {
        return;
    }

    let tokens = greedy_lz77(input, start, end);
    if tokens.len() < 128 {
        return;
    }
    let whole_bits = estimate_dynamic_bits(&tokens);

    // Evaluate 7 candidate split positions across the token stream.
    let mut best_gain = 0_i64;
    let mut best_byte_split = None;
    let steps = 8_usize;

    let mut byte_offsets = Vec::with_capacity(tokens.len() + 1);
    let mut cursor = start;
    byte_offsets.push(cursor);
    for &tok in &tokens {
        cursor += match tok {
            Token::Literal(_) => 1,
            Token::Match { len, .. } => usize::from(len),
        };
        byte_offsets.push(cursor);
    }

    for s in 1..steps {
        let tok_mid = (tokens.len() * s) / steps;
        let byte_mid = byte_offsets[tok_mid];
        if byte_mid.saturating_sub(start) < MIN_SPLIT_BLOCK
            || end.saturating_sub(byte_mid) < MIN_SPLIT_BLOCK
        {
            continue;
        }
        let left_bits = estimate_dynamic_bits(&tokens[..tok_mid]);
        let right_bits = estimate_dynamic_bits(&tokens[tok_mid..]);
        let split_bits = left_bits.saturating_add(right_bits);
        let gain = whole_bits as i64 - split_bits as i64;
        // Require a clear net savings (at least 64 bits) to justify an extra block header.
        if gain > best_gain && gain >= 64 {
            best_gain = gain;
            best_byte_split = Some(byte_mid);
        }
    }

    if let Some(split) = best_byte_split {
        out.push(split);
        collect_adaptive_splits(input, start, split, out, depth + 1);
        collect_adaptive_splits(input, split, end, out, depth + 1);
    }
}

/// Encodes `input[start..end]` as the smallest valid `Deflate` block (stored, fixed, or iterated
/// optimal dynamic Huffman).
fn encode_block(
    writer: &mut BitWriter,
    input: &[u8],
    start: usize,
    end: usize,
    is_final: bool,
    iterations: usize,
) {
    let block_data = &input[start..end];
    let chains = MatchFinder::build(input, start, end);

    let mut best_tokens = greedy_lz77_with_finder(input, start, end, &chains);
    let mut best_bits = exact_block_bit_len(&best_tokens, block_data.len());

    let (lit_f, dist_f) = count_frequencies(&best_tokens);
    let mut model = CostModel::from_freqs(&lit_f, &dist_f);
    let mut prev_bits = best_bits;

    for iter in 0..iterations {
        let candidate = optimal_lz77(input, start, end, &chains, &model);
        let cand_bits = exact_block_bit_len(&candidate, block_data.len());
        if cand_bits < best_bits {
            best_bits = cand_bits;
            best_tokens = candidate.clone();
        }
        let (cf_lit, cf_dist) = count_frequencies(&candidate);
        if iter % 2 == 0 {
            let lit_lens = package_merge(&cf_lit, 15);
            let dist_lens = package_merge_dist(&cf_dist);
            let next_model = CostModel::from_lengths(&lit_lens, &dist_lens);
            model = blend_models(&model, &next_model, 0.75);
        } else {
            let ent_model = CostModel::from_freqs(&cf_lit, &cf_dist);
            model = blend_models(&model, &ent_model, 0.5);
        }
        // Early stop when converged across consecutive iterations after initial refinement.
        if iter >= 3 && cand_bits == prev_bits && cand_bits == best_bits {
            break;
        }
        prev_bits = cand_bits;
    }

    // Choose the smallest representation among Stored, Fixed Huffman, and Dynamic Huffman.
    let stored_bits = stored_block_bits(block_data.len(), writer.bit_offset());
    let fixed_bits = fixed_block_bits(&best_tokens);
    let dynamic_plan = DynamicPlan::build(&best_tokens);
    let dynamic_bits = dynamic_plan.total_bits();

    if stored_bits <= fixed_bits && stored_bits <= dynamic_bits {
        write_stored_blocks(writer, block_data, is_final);
    } else if fixed_bits <= dynamic_bits {
        write_fixed_block(writer, &best_tokens, is_final);
    } else {
        dynamic_plan.write(writer, &best_tokens, is_final);
    }
}

fn blend_models(prev: &CostModel, next: &CostModel, alpha: f64) -> CostModel {
    let beta = 1.0 - alpha;
    let mut litlen = [0.0; NUM_LITLEN];
    for i in 0..NUM_LITLEN {
        litlen[i] = (beta * prev.litlen[i] + alpha * next.litlen[i]).clamp(1.0, 15.0);
    }
    let mut dist = [0.0; NUM_DIST];
    for i in 0..NUM_DIST {
        dist[i] = (beta * prev.dist[i] + alpha * next.dist[i]).clamp(1.0, 15.0);
    }
    CostModel { litlen, dist }
}

/// Fast hash-chain match finder covering `input[window_start..end]`.
struct MatchFinder {
    window_start: usize,
    prev: Vec<u32>,
}

impl MatchFinder {
    fn build(input: &[u8], start: usize, end: usize) -> Self {
        let window_start = start.saturating_sub(MAX_DIST);
        let span = end.saturating_sub(window_start);
        let mut head = vec![u32::MAX; HASH_SIZE];
        let mut prev = vec![u32::MAX; span];

        if span >= MIN_LEN {
            for (rel, prev_slot) in prev.iter_mut().enumerate().take((span - MIN_LEN) + 1) {
                let abs = window_start + rel;
                let h = hash3(input[abs], input[abs + 1], input[abs + 2]);
                *prev_slot = head[h];
                head[h] = rel as u32;
            }
        }

        Self { window_start, prev }
    }

    /// Populates `sublen[len] = best_distance` for all match lengths `3..=best_len` starting at
    /// absolute position `pos` in `input[..end]`. Returns `best_len` (`0` if no match >= 3).
    fn find_matches(
        &self,
        input: &[u8],
        pos: usize,
        end: usize,
        sublen: &mut [u16; MAX_LEN + 1],
    ) -> usize {
        let avail = end.saturating_sub(pos).min(MAX_LEN);
        if avail < MIN_LEN {
            return 0;
        }
        let rel = pos - self.window_start;
        let mut cur = self.prev[rel];
        let mut best_len = 0_usize;
        let mut steps = 0_usize;

        // Fast-path RLE check for repeated single byte runs (`pos > 0` and `input[pos - 1] == b`).
        if pos > 0 && input[pos] == input[pos - 1] {
            let b = input[pos];
            let mut rle = 0_usize;
            while rle < avail && input[pos + rle] == b {
                rle += 1;
            }
            if rle >= MIN_LEN {
                for slot in &mut sublen[MIN_LEN..=rle] {
                    *slot = 1;
                }
                best_len = rle;
                if best_len == avail {
                    return best_len;
                }
            }
        }

        while cur != u32::MAX && steps < MAX_CHAIN {
            steps += 1;
            let cand_abs = self.window_start + cur as usize;
            let dist = pos.saturating_sub(cand_abs);
            if dist == 0 || dist > MAX_DIST {
                break;
            }

            // Quick boundary filter before full comparison.
            if best_len < avail
                && (best_len < MIN_LEN || input[cand_abs + best_len] == input[pos + best_len])
                && input[cand_abs] == input[pos]
                && input[cand_abs + 1] == input[pos + 1]
                && input[cand_abs + 2] == input[pos + 2]
            {
                let mut mlen = 3_usize;
                while mlen < avail && input[cand_abs + mlen] == input[pos + mlen] {
                    mlen += 1;
                }
                if mlen > best_len {
                    let dist_u16 = dist as u16;
                    for slot in &mut sublen[best_len.max(MIN_LEN - 1) + 1..=mlen] {
                        *slot = dist_u16;
                    }
                    best_len = mlen;
                    if best_len == avail {
                        break;
                    }
                }
            }

            let next = self.prev[cur as usize];
            if next >= cur {
                break;
            }
            cur = next;
        }

        best_len
    }
}

#[inline]
fn hash3(a: u8, b: u8, c: u8) -> usize {
    (((usize::from(a) << 10) ^ (usize::from(b) << 5) ^ usize::from(c)) * 2654435761) & HASH_MASK
}

/// Fast greedy `LZ77` pass used for initial statistics and block-split evaluation.
fn greedy_lz77(input: &[u8], start: usize, end: usize) -> Vec<Token> {
    let finder = MatchFinder::build(input, start, end);
    greedy_lz77_with_finder(input, start, end, &finder)
}

fn greedy_lz77_with_finder(
    input: &[u8],
    start: usize,
    end: usize,
    finder: &MatchFinder,
) -> Vec<Token> {
    let mut tokens = Vec::with_capacity((end - start) / 2 + 16);
    let mut sublen = [0_u16; MAX_LEN + 1];
    let mut pos = start;
    while pos < end {
        let best = finder.find_matches(input, pos, end, &mut sublen);
        if best >= MIN_LEN {
            tokens.push(Token::Match {
                len: best as u16,
                dist: sublen[best],
            });
            pos += best;
        } else {
            tokens.push(Token::Literal(input[pos]));
            pos += 1;
        }
    }
    tokens
}

/// Forward shortest-path dynamic-programming `LZ77` parser minimizing total bit cost under `model`.
fn optimal_lz77(
    input: &[u8],
    start: usize,
    end: usize,
    finder: &MatchFinder,
    model: &CostModel,
) -> Vec<Token> {
    let n = end - start;
    let mut cost = vec![f64::INFINITY; n + 1];
    let mut choice_len = vec![0_u16; n + 1];
    let mut choice_dist = vec![0_u16; n + 1];
    cost[0] = 0.0;

    let mut sublen = [0_u16; MAX_LEN + 1];
    let mut i = 0_usize;

    while i < n {
        let base_cost = cost[i];
        if !base_cost.is_finite() {
            i += 1;
            continue;
        }
        let abs = start + i;
        let lit_byte = input[abs];
        let lit_cost = base_cost + model.litlen[usize::from(lit_byte)];
        if lit_cost < cost[i + 1] {
            cost[i + 1] = lit_cost;
            choice_len[i + 1] = 1;
            choice_dist[i + 1] = 0;
        }

        let best = finder.find_matches(input, abs, end, &mut sublen);
        if best >= MIN_LEN {
            // If we hit a very long RLE run (dist == 1, len == MAX_LEN), skip redundant inner states.
            if best == MAX_LEN && sublen[MAX_LEN] == 1 {
                let (lsym, lextra) = length_symbol_extra(MAX_LEN as u16);
                let (dsym, dextra) = dist_symbol_extra(1);
                let mcost = base_cost
                    + model.litlen[lsym]
                    + f64::from(lextra)
                    + model.dist[dsym]
                    + f64::from(dextra);
                if mcost < cost[i + MAX_LEN] {
                    cost[i + MAX_LEN] = mcost;
                    choice_len[i + MAX_LEN] = MAX_LEN as u16;
                    choice_dist[i + MAX_LEN] = 1;
                }
                // Still allow shorter lengths near the end of the run if needed, otherwise leap.
                let next_diff = (abs + MAX_LEN < end) && input[abs + MAX_LEN] == lit_byte;
                if next_diff {
                    i += MAX_LEN;
                    continue;
                }
            }

            for (mlen, &dist) in sublen.iter().enumerate().take(best + 1).skip(MIN_LEN) {
                let (lsym, lextra) = length_symbol_extra(mlen as u16);
                let (dsym, dextra) = dist_symbol_extra(dist);
                let mcost = base_cost
                    + model.litlen[lsym]
                    + f64::from(lextra)
                    + model.dist[dsym]
                    + f64::from(dextra);
                let target = i + mlen;
                if mcost < cost[target] {
                    cost[target] = mcost;
                    choice_len[target] = mlen as u16;
                    choice_dist[target] = dist;
                }
            }
        }
        i += 1;
    }

    // Backtrack from `n` to `0`.
    let mut rev_tokens = Vec::with_capacity(n / 2 + 8);
    let mut cur = n;
    while cur > 0 {
        let len = usize::from(choice_len[cur]).max(1);
        let dist = choice_dist[cur];
        let prev = cur - len;
        if len == 1 || dist == 0 {
            rev_tokens.push(Token::Literal(input[start + prev]));
        } else {
            rev_tokens.push(Token::Match {
                len: len as u16,
                dist,
            });
        }
        cur = prev;
    }
    rev_tokens.reverse();
    rev_tokens
}

fn count_frequencies(tokens: &[Token]) -> ([u32; NUM_LITLEN], [u32; NUM_DIST]) {
    let mut litlen = [0_u32; NUM_LITLEN];
    let mut dist = [0_u32; NUM_DIST];
    for &tok in tokens {
        match tok {
            Token::Literal(b) => litlen[usize::from(b)] += 1,
            Token::Match { len, dist: d } => {
                let (lsym, _) = length_symbol_extra(len);
                let (dsym, _) = dist_symbol_extra(d);
                litlen[lsym] += 1;
                dist[dsym] += 1;
            }
        }
    }
    litlen[256] = 1; // End-of-block symbol
    (litlen, dist)
}

fn exact_block_bit_len(tokens: &[Token], raw_len: usize) -> usize {
    let stored = stored_block_bits(raw_len, 0);
    let fixed = fixed_block_bits(tokens);
    let dynamic = DynamicPlan::build(tokens).total_bits();
    stored.min(fixed).min(dynamic)
}

fn estimate_dynamic_bits(tokens: &[Token]) -> usize {
    DynamicPlan::build(tokens).total_bits()
}

// =========================================================================
// Package-Merge Length-Limited Canonical Huffman
// =========================================================================

#[derive(Clone, Copy)]
enum PmNode {
    Leaf(u16),
    Pair(usize, usize),
}

/// Computes optimal length-limited Huffman code lengths (`<= max_bits`) using Package-Merge.
fn package_merge<const N: usize>(freqs: &[u32; N], max_bits: usize) -> [u8; N] {
    let mut lengths = [0_u8; N];
    let mut active: Vec<(u64, u16)> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f > 0)
        .map(|(sym, &f)| (u64::from(f), sym as u16))
        .collect();

    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[usize::from(active[0].1)] = 1;
        return lengths;
    }

    active.sort_unstable();
    let k = active.len();
    let mut arena: Vec<PmNode> = Vec::with_capacity(k * max_bits * 2);

    // Level 0: single-symbol leaves.
    let mut level: Vec<(u64, usize)> = Vec::with_capacity(k * 2);
    for &(w, sym) in &active {
        let idx = arena.len();
        arena.push(PmNode::Leaf(sym));
        level.push((w, idx));
    }

    for _ in 1..max_bits {
        // Pair adjacent items from previous level.
        let mut packages: Vec<(u64, usize)> = Vec::with_capacity(level.len() / 2);
        for pair in level.as_chunks::<2>().0 {
            let idx = arena.len();
            arena.push(PmNode::Pair(pair[0].1, pair[1].1));
            packages.push((pair[0].0.saturating_add(pair[1].0), idx));
        }

        // Merge sorted `active` leaves with sorted `packages`.
        let mut merged: Vec<(u64, usize)> = Vec::with_capacity(k + packages.len());
        let mut li = 0_usize;
        let mut pi = 0_usize;
        while li < k && pi < packages.len() {
            if active[li].0 <= packages[pi].0 {
                let idx = arena.len();
                arena.push(PmNode::Leaf(active[li].1));
                merged.push((active[li].0, idx));
                li += 1;
            } else {
                merged.push(packages[pi]);
                pi += 1;
            }
        }
        while li < k {
            let idx = arena.len();
            arena.push(PmNode::Leaf(active[li].1));
            merged.push((active[li].0, idx));
            li += 1;
        }
        while pi < packages.len() {
            merged.push(packages[pi]);
            pi += 1;
        }
        level = merged;
    }

    // Select the first `2*k - 2` items from the final level and count leaf occurrences.
    let take = (2 * k - 2).min(level.len());
    let mut stack = Vec::with_capacity(64);
    for &(_, root) in &level[..take] {
        stack.push(root);
        while let Some(node_idx) = stack.pop() {
            match arena[node_idx] {
                PmNode::Leaf(sym) => lengths[usize::from(sym)] += 1,
                PmNode::Pair(left, right) => {
                    stack.push(left);
                    stack.push(right);
                }
            }
        }
    }

    lengths
}

/// Package-Merge for the distance alphabet, guaranteeing at least one non-zero code length
/// (required by `RFC 1951` `HDIST` encoding when a block has only literals).
fn package_merge_dist(freqs: &[u32; NUM_DIST]) -> [u8; NUM_DIST] {
    let mut lens = package_merge(freqs, 15);
    if lens.iter().all(|&l| l == 0) {
        lens[0] = 1;
    }
    lens
}

/// Builds canonical Huffman codes (MSB-first integers) from code lengths per `RFC 1951` 3.2.2.
fn canonical_codes<const N: usize>(lengths: &[u8; N], max_bits: usize) -> [u16; N] {
    let mut bl_count = [0_u16; 16];
    for &len in lengths {
        if len > 0 {
            bl_count[usize::from(len)] += 1;
        }
    }
    let mut next_code = [0_u16; 16];
    let mut code = 0_u16;
    for bits in 1..=max_bits {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut codes = [0_u16; N];
    for (sym, &len) in lengths.iter().enumerate() {
        if len > 0 {
            let b = usize::from(len);
            codes[sym] = next_code[b];
            next_code[b] += 1;
        }
    }
    codes
}

// =========================================================================
// Dynamic Huffman Block Plan & RLE Header Encoding
// =========================================================================

#[derive(Clone, Copy)]
struct ClToken {
    sym: u8,
    extra_val: u8,
    extra_bits: u8,
}

struct DynamicPlan {
    litlen_lens: [u8; NUM_LITLEN],
    dist_lens: [u8; NUM_DIST],
    cl_lens: [u8; NUM_CL],
    hlit: usize,
    hdist: usize,
    hclen: usize,
    cl_tokens: Vec<ClToken>,
    header_bits: usize,
    payload_bits: usize,
}

impl DynamicPlan {
    fn build(tokens: &[Token]) -> Self {
        let (lit_freq, dist_freq) = count_frequencies(tokens);
        let litlen_lens = package_merge(&lit_freq, 15);
        let dist_lens = package_merge_dist(&dist_freq);

        let mut hlit = NUM_LITLEN;
        while hlit > 257 && litlen_lens[hlit - 1] == 0 {
            hlit -= 1;
        }
        let mut hdist = NUM_DIST;
        while hdist > 1 && dist_lens[hdist - 1] == 0 {
            hdist -= 1;
        }

        let mut combined = Vec::with_capacity(hlit + hdist);
        combined.extend_from_slice(&litlen_lens[..hlit]);
        combined.extend_from_slice(&dist_lens[..hdist]);

        let cl_tokens = rle_code_lengths(&combined);
        let mut cl_freq = [0_u32; NUM_CL];
        for tok in &cl_tokens {
            cl_freq[usize::from(tok.sym)] += 1;
        }
        let cl_lens = package_merge(&cl_freq, 7);

        let mut hclen = NUM_CL;
        while hclen > 4 && cl_lens[CL_ORDER[hclen - 1]] == 0 {
            hclen -= 1;
        }

        // Exact dynamic header bit count: 3 (BFINAL+BTYPE) + 5+5+4 + 3*hclen + encoded CL tokens.
        let mut header_bits = 3 + 5 + 5 + 4 + 3 * hclen;
        for tok in &cl_tokens {
            header_bits += usize::from(cl_lens[usize::from(tok.sym)]) + usize::from(tok.extra_bits);
        }

        // Exact compressed payload bit count including EOB.
        let mut payload_bits = usize::from(litlen_lens[256]);
        for &tok in tokens {
            match tok {
                Token::Literal(b) => payload_bits += usize::from(litlen_lens[usize::from(b)]),
                Token::Match { len, dist } => {
                    let (lsym, lextra) = length_symbol_extra(len);
                    let (dsym, dextra) = dist_symbol_extra(dist);
                    payload_bits += usize::from(litlen_lens[lsym])
                        + usize::from(lextra)
                        + usize::from(dist_lens[dsym])
                        + usize::from(dextra);
                }
            }
        }

        Self {
            litlen_lens,
            dist_lens,
            cl_lens,
            hlit,
            hdist,
            hclen,
            cl_tokens,
            header_bits,
            payload_bits,
        }
    }

    const fn total_bits(&self) -> usize {
        self.header_bits + self.payload_bits
    }

    fn write(&self, writer: &mut BitWriter, tokens: &[Token], is_final: bool) {
        let litlen_codes = canonical_codes(&self.litlen_lens, 15);
        let dist_codes = canonical_codes(&self.dist_lens, 15);
        let cl_codes = canonical_codes(&self.cl_lens, 7);

        writer.write_bits(u32::from(is_final), 1);
        writer.write_bits(2, 2); // BTYPE = 10 (dynamic)
        writer.write_bits((self.hlit - 257) as u32, 5);
        writer.write_bits((self.hdist - 1) as u32, 5);
        writer.write_bits((self.hclen - 4) as u32, 4);

        for &sym in &CL_ORDER[..self.hclen] {
            writer.write_bits(u32::from(self.cl_lens[sym]), 3);
        }
        for tok in &self.cl_tokens {
            let sym = usize::from(tok.sym);
            writer.write_huffman(cl_codes[sym], self.cl_lens[sym]);
            if tok.extra_bits > 0 {
                writer.write_bits(u32::from(tok.extra_val), tok.extra_bits);
            }
        }

        for &tok in tokens {
            match tok {
                Token::Literal(b) => {
                    let sym = usize::from(b);
                    writer.write_huffman(litlen_codes[sym], self.litlen_lens[sym]);
                }
                Token::Match { len, dist } => {
                    let (lsym, lextra) = length_symbol_extra(len);
                    writer.write_huffman(litlen_codes[lsym], self.litlen_lens[lsym]);
                    if lextra > 0 {
                        let base = LEN_BASE[lsym - 257];
                        writer.write_bits(u32::from(len - base), lextra);
                    }
                    let (dsym, dextra) = dist_symbol_extra(dist);
                    writer.write_huffman(dist_codes[dsym], self.dist_lens[dsym]);
                    if dextra > 0 {
                        let base = DIST_BASE[dsym];
                        writer.write_bits(u32::from(dist - base), dextra);
                    }
                }
            }
        }
        writer.write_huffman(litlen_codes[256], self.litlen_lens[256]);
    }
}

/// RLE-encodes combined litlen+dist code lengths into `RFC 1951` symbols `0..=18`.
fn rle_code_lengths(lens: &[u8]) -> Vec<ClToken> {
    let mut out = Vec::with_capacity(lens.len());
    let mut i = 0_usize;
    while i < lens.len() {
        let val = lens[i];
        let mut run = 1_usize;
        while i + run < lens.len() && lens[i + run] == val {
            run += 1;
        }
        if val == 0 {
            let mut rem = run;
            while rem > 0 {
                if rem >= 11 {
                    let chunk = rem.min(138);
                    out.push(ClToken {
                        sym: 18,
                        extra_val: (chunk - 11) as u8,
                        extra_bits: 7,
                    });
                    rem -= chunk;
                } else if rem >= 3 {
                    out.push(ClToken {
                        sym: 17,
                        extra_val: (rem - 3) as u8,
                        extra_bits: 3,
                    });
                    rem = 0;
                } else {
                    out.push(ClToken {
                        sym: 0,
                        extra_val: 0,
                        extra_bits: 0,
                    });
                    rem -= 1;
                }
            }
        } else {
            out.push(ClToken {
                sym: val,
                extra_val: 0,
                extra_bits: 0,
            });
            let mut rem = run - 1;
            while rem > 0 {
                if rem >= 3 {
                    let chunk = rem.min(6);
                    out.push(ClToken {
                        sym: 16,
                        extra_val: (chunk - 3) as u8,
                        extra_bits: 2,
                    });
                    rem -= chunk;
                } else {
                    out.push(ClToken {
                        sym: val,
                        extra_val: 0,
                        extra_bits: 0,
                    });
                    rem -= 1;
                }
            }
        }
        i += run;
    }
    out
}

// =========================================================================
// Stored & Fixed Huffman Block Encoders
// =========================================================================

fn stored_block_bits(len: usize, current_bit_offset: usize) -> usize {
    let chunks = len.div_ceil(65_535).max(1);
    let pad_first = (8 - ((current_bit_offset + 3) % 8)) % 8;
    let first_hdr = 3 + pad_first + 32;
    let extra_hdrs = (chunks - 1) * (3 + 5 + 32);
    first_hdr + extra_hdrs + len * 8
}

fn write_stored_blocks(writer: &mut BitWriter, data: &[u8], is_final: bool) {
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[]]
    } else {
        data.chunks(65_535).collect()
    };
    let last_idx = chunks.len() - 1;
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let fin = is_final && idx == last_idx;
        writer.write_bits(u32::from(fin), 1);
        writer.write_bits(0, 2); // BTYPE = 00 (stored)
        writer.align_byte();
        let len = chunk.len() as u16;
        writer.write_u16_le(len);
        writer.write_u16_le(!len);
        writer.write_bytes(chunk);
    }
}

fn fixed_block_bits(tokens: &[Token]) -> usize {
    let mut bits = 3 + 7; // header + EOB (7 bits)
    for &tok in tokens {
        match tok {
            Token::Literal(b) => bits += if b <= 143 { 8 } else { 9 },
            Token::Match { len, dist } => {
                let (lsym, lextra) = length_symbol_extra(len);
                let (_, dextra) = dist_symbol_extra(dist);
                let lbits = if lsym <= 279 { 7 } else { 8 };
                bits += lbits + usize::from(lextra) + 5 + usize::from(dextra);
            }
        }
    }
    bits
}

fn write_fixed_block(writer: &mut BitWriter, tokens: &[Token], is_final: bool) {
    writer.write_bits(u32::from(is_final), 1);
    writer.write_bits(1, 2); // BTYPE = 01 (fixed)
    for &tok in tokens {
        match tok {
            Token::Literal(b) => {
                let (code, len) = fixed_litlen_code(usize::from(b));
                writer.write_huffman(code, len);
            }
            Token::Match { len, dist } => {
                let (lsym, lextra) = length_symbol_extra(len);
                let (lcode, lbits) = fixed_litlen_code(lsym);
                writer.write_huffman(lcode, lbits);
                if lextra > 0 {
                    writer.write_bits(u32::from(len - LEN_BASE[lsym - 257]), lextra);
                }
                let (dsym, dextra) = dist_symbol_extra(dist);
                writer.write_huffman(dsym as u16, 5);
                if dextra > 0 {
                    writer.write_bits(u32::from(dist - DIST_BASE[dsym]), dextra);
                }
            }
        }
    }
    let (eob_code, eob_len) = fixed_litlen_code(256);
    writer.write_huffman(eob_code, eob_len);
}

#[inline]
const fn fixed_litlen_code(sym: usize) -> (u16, u8) {
    match sym {
        0..=143 => ((0x30 + sym) as u16, 8),
        144..=255 => ((0x190 + (sym - 144)) as u16, 9),
        256..=279 => ((sym - 256) as u16, 7),
        _ => ((0xC0 + (sym - 280)) as u16, 8),
    }
}

// =========================================================================
// Length / Distance Symbol Lookup & LSB-First BitWriter
// =========================================================================

#[inline]
fn length_symbol_extra(len: u16) -> (usize, u8) {
    if len == 258 {
        return (285, 0);
    }
    // Binary search on `LEN_BASE[..28]` (strictly increasing).
    let idx = match LEN_BASE[..28].binary_search(&len) {
        Ok(i) => i,
        Err(next) => next.saturating_sub(1),
    };
    (257 + idx, LEN_EXTRA[idx])
}

#[inline]
fn dist_symbol_extra(dist: u16) -> (usize, u8) {
    let idx = match DIST_BASE.binary_search(&dist) {
        Ok(i) => i,
        Err(next) => next.saturating_sub(1),
    };
    (idx, DIST_EXTRA[idx])
}

struct BitWriter {
    bytes: Vec<u8>,
    acc: u64,
    bits: u8,
}

impl BitWriter {
    const fn new() -> Self {
        Self {
            bytes: Vec::new(),
            acc: 0,
            bits: 0,
        }
    }

    const fn bit_offset(&self) -> usize {
        self.bits as usize
    }

    #[inline]
    fn write_bits(&mut self, value: u32, count: u8) {
        self.acc |= u64::from(value) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.bytes.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    /// Writes a canonical MSB-first Huffman code in `RFC 1951` bit order (MSB of code goes into
    /// the least-significant pending bit).
    #[inline]
    fn write_huffman(&mut self, code: u16, len: u8) {
        if len == 0 || len > 16 {
            return;
        }
        let reversed = code.reverse_bits() >> (16 - len);
        self.write_bits(u32::from(reversed), len);
    }

    fn align_byte(&mut self) {
        if self.bits > 0 {
            self.bytes.push((self.acc & 0xFF) as u8);
            self.acc = 0;
            self.bits = 0;
        }
    }

    fn write_u16_le(&mut self, value: u16) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn write_bytes(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
    }

    fn finish(mut self) -> Vec<u8> {
        self.align_byte();
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Filter, Predictor, decode, encode_flate};

    fn decode_zlib(bytes: &[u8], limit: usize) -> Vec<u8> {
        let decoded = decode(bytes, &Filter::Flate(Predictor::default()), limit);
        assert_eq!(decoded.error, None, "zlib decode must succeed cleanly");
        decoded.data
    }

    #[test]
    fn empty_and_tiny_inputs_round_trip() {
        for input in [
            &b""[..],
            &b"A"[..],
            &b"Hello, optimal deflate!"[..],
            &b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"[..],
        ] {
            let encoded = encode_zlib_optimal(input, 5);
            let decoded = decode_zlib(&encoded, input.len() + 64);
            assert_eq!(decoded, input, "input len {}", input.len());
        }
    }

    #[test]
    fn repetitive_pdf_stream_is_smaller_or_equal_to_standard_flate() {
        let mut pdf_stream = Vec::new();
        for i in 0..300 {
            pdf_stream.extend_from_slice(
                format!(
                    "q 1 0 0 1 {} {} cm 0.1 0.2 0.3 rg 0 0 120 18 re f \
                     BT /F1 11 Tf 4 5 Td (Invoice Line Item #{i:04} Total: 123.45) Tj ET Q\n",
                    (i % 5) * 120,
                    (i / 5) * 20
                )
                .as_bytes(),
            );
        }

        let standard = encode_flate(&pdf_stream, 6);
        let optimal = encode_zlib_optimal(&pdf_stream, 8);
        let decoded = decode_zlib(&optimal, pdf_stream.len() + 1024);

        assert_eq!(decoded, pdf_stream);
        assert!(
            optimal.len() <= standard.len(),
            "expected optimal ({}) <= standard flate ({})",
            optimal.len(),
            standard.len()
        );
    }

    #[test]
    fn incompressible_and_mixed_regime_stream_round_trips() {
        let mut data = Vec::new();
        // Regime 1: ASCII text block.
        for i in 0..250 {
            data.extend_from_slice(format!("Row {i:03}: alpha beta gamma delta\n").as_bytes());
        }
        // Regime 2: Pseudo-random high-entropy bytes (exercises stored-block fallback & splitting).
        let mut state = 0x1234_5678_u32;
        for _ in 0..8_192 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            data.push((state >> 24) as u8);
        }
        // Regime 3: Repeated binary pattern.
        for _ in 0..2_000 {
            data.extend_from_slice(&[0x00, 0xFF, 0xAA, 0x55, 0x12, 0x34]);
        }

        let optimal = encode_zlib_optimal(&data, 4);
        let decoded = decode_zlib(&optimal, data.len() + 1024);
        assert_eq!(decoded, data);
    }

    #[test]
    fn raw_deflate_matches_zlib_payload() {
        let sample = b"BT /F1 12 Tf 10 20 Td (Raw Deflate Check) Tj ET\n".repeat(40);
        let raw = encode_deflate_optimal(&sample, 5);
        let mut wrapped = Vec::with_capacity(raw.len() + 6);
        wrapped.extend_from_slice(&[0x78, 0xDA]);
        wrapped.extend_from_slice(&raw);
        wrapped.extend_from_slice(&adler32(&sample).to_be_bytes());
        assert_eq!(decode_zlib(&wrapped, sample.len() + 64), sample);
    }
}
