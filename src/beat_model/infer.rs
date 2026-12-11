//! Pure-Rust AVX2+FMA Beat This! (`final0` int8) inference engine with scalar fallback.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;
use std::{
    path::Path,
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
};

use super::{
    BANDS, WINDOW_FRAMES,
    weights::{AttnWeights, DenseWeight, LinearWeight, MlpWeights, QuantWeight, Weights},
};

const HEAD_DIM: usize = 32;
const GEMM_KB: usize = 256;
const SDPA_BK: usize = 64;
// Caps chunked frontend attention QKV scratch at 6 MiB instead of 17.6 MiB.
const ATTN_QKV_MAX_FLOATS: usize = 6 * 1024 * 1024 / 4;

/// Loaded Beat This! (`final0` int8) model ready for repeated predictions.
pub struct Model {
    w: Weights,
    use_avx2: bool,
    pool: WorkerPool,
}

impl Model {
    // Maps and validates weight.bin for inference.
    pub fn load(path: &Path) -> Result<Self, String> {
        let w = Weights::load(path)?;
        Ok(Self {
            w,
            use_avx2: has_avx2_fma(),
            pool: WorkerPool::new(worker_count()),
        })
    }

    /// Runs a full `[1500, 128]` mel window and returns `(beats, downbeats)` logits.
    pub fn predict(
        &self,
        mel: &[f32],
        is_cancelled: impl Fn() -> bool,
    ) -> Result<(Vec<f32>, Vec<f32>), String> {
        if mel.len() != WINDOW_FRAMES * BANDS {
            return Err(format!(
                "expected {} mel floats, got {}",
                WINDOW_FRAMES * BANDS,
                mel.len()
            ));
        }
        check_cancel(&is_cancelled)?;

        let mut x = self.run_stem(mel);

        for (idx, blk) in self.w.frontend.iter().enumerate() {
            check_cancel(&is_cancelled)?;
            self.run_attention(
                &mut x,
                WINDOW_FRAMES,
                blk.freq_bins,
                blk.dim,
                blk.heads,
                &blk.attnf,
                &blk.rope_cos,
                &blk.rope_sin,
            );
            check_cancel(&is_cancelled)?;
            self.run_mlp(&mut x, WINDOW_FRAMES * blk.freq_bins, blk.dim, &blk.fff);
            check_cancel(&is_cancelled)?;

            let mut xt = transpose_tf_to_ft(&x, WINDOW_FRAMES, blk.freq_bins, blk.dim);
            // Free dead `[T, F, C]` tensor before time attention and downsample run.
            drop(std::mem::take(&mut x));
            self.run_attention(
                &mut xt,
                blk.freq_bins,
                WINDOW_FRAMES,
                blk.dim,
                blk.heads,
                &blk.attnt,
                &self.w.time_rope_cos,
                &self.w.time_rope_sin,
            );
            check_cancel(&is_cancelled)?;
            self.run_mlp(&mut xt, blk.freq_bins * WINDOW_FRAMES, blk.dim, &blk.fft);
            check_cancel(&is_cancelled)?;

            x = self.run_downsample(&xt, blk.freq_bins, blk.dim, &blk.downsample);
            drop(xt);
            // Block 2 ends with `[T=1500, F=4, C=256]`; flatten as `[T, C, F]` -> `[1500, 1024]`.
            if idx == 2 {
                let mut flat = vec![0.0f32; WINDOW_FRAMES * 1024];
                for t in 0..WINDOW_FRAMES {
                    let src = &x[t * 4 * 256..(t + 1) * 4 * 256];
                    let dst = &mut flat[t * 1024..(t + 1) * 1024];
                    for f in 0..4 {
                        for c in 0..256 {
                            dst[c * 4 + f] = src[f * 256 + c];
                        }
                    }
                }
                drop(std::mem::take(&mut x));
                let mut proj = vec![0.0f32; WINDOW_FRAMES * 512];
                self.quant_linear(&flat, &self.w.frontend_linear, &mut proj, false);
                drop(flat);
                x = proj;
            }
        }

        for blk in &self.w.transformer {
            check_cancel(&is_cancelled)?;
            self.run_attention(
                &mut x,
                1,
                WINDOW_FRAMES,
                512,
                16,
                &blk.attn,
                &self.w.time_rope_cos,
                &self.w.time_rope_sin,
            );
            check_cancel(&is_cancelled)?;
            self.run_mlp(&mut x, WINDOW_FRAMES, 512, &blk.mlp);
        }

        check_cancel(&is_cancelled)?;
        let mut normed = vec![0.0f32; WINDOW_FRAMES * 512];
        self.rms_norm(&x, &self.w.final_norm_gamma, &mut normed);

        let mut raw = vec![0.0f32; WINDOW_FRAMES * 2];
        self.dense_linear(&normed, &self.w.head, &mut raw, false);

        // SumHead: beat logit = raw_beat + raw_downbeat, downbeat logit = raw_downbeat.
        let mut beats = Vec::with_capacity(WINDOW_FRAMES);
        let mut downbeats = Vec::with_capacity(WINDOW_FRAMES);
        for t in 0..WINDOW_FRAMES {
            let b = raw[2 * t];
            let d = raw[2 * t + 1];
            beats.push(b + d);
            downbeats.push(d);
        }
        Ok((beats, downbeats))
    }

    /// Stem bn1d + `[32, 1, 4, 3]` conv + exact GELU -> `[1500, 32, 32]`.
    fn run_stem(&self, mel: &[f32]) -> Vec<f32> {
        let mut bn = vec![0.0f32; WINDOW_FRAMES * BANDS];
        for t in 0..WINDOW_FRAMES {
            let src = &mel[t * BANDS..(t + 1) * BANDS];
            let dst = &mut bn[t * BANDS..(t + 1) * BANDS];
            for c in 0..BANDS {
                dst[c] = src[c] * self.w.stem_bn_scale[c] + self.w.stem_bn_shift[c];
            }
        }

        let mut out = vec![0.0f32; WINDOW_FRAMES * 32 * 32];
        let w = &self.w.stem_conv_w;
        let b = &self.w.stem_conv_b;
        let use_avx2 = self.use_avx2;

        self.pool
            .parallel_chunks(&mut out, 32 * 32, |t_start, chunk| {
                let frames = chunk.len() / (32 * 32);
                for dt in 0..frames {
                    let t = t_start + dt;
                    let dst_t = &mut chunk[dt * 32 * 32..(dt + 1) * 32 * 32];
                    for f in 0..32 {
                        let f0 = f * 4;
                        let dst_f = &mut dst_t[f * 32..(f + 1) * 32];
                        for co in 0..32 {
                            let mut acc = b[co];
                            let wco = &w[co * 12..(co + 1) * 12];
                            if t > 0 {
                                let row = &bn[(t - 1) * BANDS + f0..(t - 1) * BANDS + f0 + 4];
                                acc += row[0] * wco[0]
                                    + row[1] * wco[1]
                                    + row[2] * wco[2]
                                    + row[3] * wco[3];
                            }
                            let row = &bn[t * BANDS + f0..t * BANDS + f0 + 4];
                            acc += row[0] * wco[4]
                                + row[1] * wco[5]
                                + row[2] * wco[6]
                                + row[3] * wco[7];
                            if t + 1 < WINDOW_FRAMES {
                                let row = &bn[(t + 1) * BANDS + f0..(t + 1) * BANDS + f0 + 4];
                                acc += row[0] * wco[8]
                                    + row[1] * wco[9]
                                    + row[2] * wco[10]
                                    + row[3] * wco[11];
                            }
                            dst_f[co] = acc;
                        }
                    }
                }
                gelu_inplace(chunk, use_avx2);
            });
        out
    }

    /// Downsample `[F_in, T=1500, C_in]` via stride `(2, 1)` conv + GELU -> `[T=1500, F_out, C_out]`.
    fn run_downsample(&self, x: &[f32], f_in: usize, c_in: usize, w: &QuantWeight) -> Vec<f32> {
        let f_out = f_in / 2;
        let c_out = w.rows;
        let k = 6 * c_in;
        let t_chunk = 300;
        let mut out = vec![0.0f32; WINDOW_FRAMES * f_out * c_out];
        let mut im2col = vec![0.0f32; t_chunk * f_out * k];

        for t0 in (0..WINDOW_FRAMES).step_by(t_chunk) {
            let tn = (WINDOW_FRAMES - t0).min(t_chunk);
            let rows = tn * f_out;
            let cols = &mut im2col[..rows * k];
            cols.fill(0.0);

            for dt in 0..tn {
                let t = t0 + dt;
                for fo in 0..f_out {
                    let dst = &mut cols[(dt * f_out + fo) * k..(dt * f_out + fo + 1) * k];
                    for kf in 0..2 {
                        let fi = fo * 2 + kf;
                        let base_f = fi * WINDOW_FRAMES * c_in;
                        if t > 0 {
                            let s = base_f + (t - 1) * c_in;
                            let d = (kf * 3) * c_in;
                            dst[d..d + c_in].copy_from_slice(&x[s..s + c_in]);
                        }
                        {
                            let s = base_f + t * c_in;
                            let d = (kf * 3 + 1) * c_in;
                            dst[d..d + c_in].copy_from_slice(&x[s..s + c_in]);
                        }
                        if t + 1 < WINDOW_FRAMES {
                            let s = base_f + (t + 1) * c_in;
                            let d = (kf * 3 + 2) * c_in;
                            dst[d..d + c_in].copy_from_slice(&x[s..s + c_in]);
                        }
                    }
                }
            }

            let out_slice = &mut out[t0 * f_out * c_out..(t0 + tn) * f_out * c_out];
            self.quant_linear(cols, w, out_slice, false);
            self.pool.parallel_chunks(out_slice, c_out, |_, chunk| {
                gelu_inplace(chunk, self.use_avx2);
            });
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn run_attention(
        &self,
        x: &mut [f32],
        batch: usize,
        seq_len: usize,
        dim: usize,
        heads: usize,
        attn: &AttnWeights,
        rope_cos: &[f32],
        rope_sin: &[f32],
    ) {
        let use_avx2 = self.use_avx2;

        if batch > 1 {
            // Chunk frontend batches evenly so QKV stays <= 6 MiB and reuse one buffer for norm + gated.
            let per_batch_qkv = seq_len * dim * 3;
            let max_batches = (ATTN_QKV_MAX_FLOATS / per_batch_qkv).clamp(1, batch);
            let chunks = batch.div_ceil(max_batches);
            let chunk_batches = batch.div_ceil(chunks);
            let chunk_tokens = chunk_batches * seq_len;
            let mut buf = vec![0.0f32; chunk_tokens * dim];
            let mut qkv = vec![0.0f32; chunk_tokens * dim * 3];
            let mut gates = vec![0.0f32; chunk_tokens * heads];

            for b0 in (0..batch).step_by(chunk_batches) {
                let nb = (batch - b0).min(chunk_batches);
                let ct = nb * seq_len;
                let x_chunk = &mut x[b0 * seq_len * dim..(b0 + nb) * seq_len * dim];
                let buf_slice = &mut buf[..ct * dim];
                let qkv_slice = &mut qkv[..ct * dim * 3];
                let gate_slice = &mut gates[..ct * heads];

                self.rms_norm(x_chunk, &attn.norm_gamma, buf_slice);
                self.quant_linear(buf_slice, &attn.qkv, qkv_slice, false);
                self.linear(buf_slice, &attn.gates, gate_slice, false);
                for g in gate_slice.iter_mut() {
                    *g = 1.0 / (1.0 + (-*g).exp());
                }

                let in_qkv = run_chunk_sdpa(
                    &self.pool, use_avx2, nb, seq_len, dim, heads, qkv_slice, gate_slice, rope_cos,
                    rope_sin, buf_slice,
                );
                let gated = if in_qkv {
                    &qkv_slice[..ct * dim]
                } else {
                    &buf_slice[..]
                };
                self.linear(gated, &attn.out, x_chunk, true);
            }
            return;
        }

        let tokens = seq_len;
        let mut normed = vec![0.0f32; tokens * dim];
        self.rms_norm(x, &attn.norm_gamma, &mut normed);

        let mut qkv = vec![0.0f32; tokens * dim * 3];
        self.quant_linear(&normed, &attn.qkv, &mut qkv, false);

        let mut gates = vec![0.0f32; tokens * heads];
        self.linear(&normed, &attn.gates, &mut gates, false);
        for g in &mut gates {
            *g = 1.0 / (1.0 + (-*g).exp());
        }
        drop(normed);

        // Parallelise across the 16 heads (every transformer layer).
        let mut head_outs = vec![0.0f32; heads * seq_len * HEAD_DIM];
        self.pool
            .parallel_chunks(&mut head_outs, seq_len * HEAD_DIM, |h_start, out_chunk| {
                let nh = out_chunk.len() / (seq_len * HEAD_DIM);
                let mut scratch = SdpaScratch::new(seq_len);
                for dh in 0..nh {
                    let h = h_start + dh;
                    sdpa_head(
                        &qkv,
                        &gates,
                        seq_len,
                        dim,
                        heads,
                        h,
                        rope_cos,
                        rope_sin,
                        &mut scratch,
                        use_avx2,
                    );
                    let dst =
                        &mut out_chunk[dh * seq_len * HEAD_DIM..(dh + 1) * seq_len * HEAD_DIM];
                    dst.copy_from_slice(&scratch.out[..seq_len * HEAD_DIM]);
                }
            });
        drop(qkv);
        drop(gates);

        // Wait until QKV and gates are freed before allocating the transposed output buffer.
        let mut gated = vec![0.0f32; tokens * dim];
        for p in 0..seq_len {
            let row = &mut gated[p * dim..(p + 1) * dim];
            for h in 0..heads {
                let src = (h * seq_len + p) * HEAD_DIM;
                row[h * HEAD_DIM..(h + 1) * HEAD_DIM]
                    .copy_from_slice(&head_outs[src..src + HEAD_DIM]);
            }
        }
        drop(head_outs);

        self.linear(&gated, &attn.out, x, true);
    }

    fn run_mlp(&self, x: &mut [f32], tokens: usize, dim: usize, mlp: &MlpWeights) {
        let ff = mlp.w1.rows;
        // Chunk large frontend token counts so hidden scratch stays under ~8 MB.
        let max_chunk = (2_097_152 / ff).max(1);
        let chunk_tokens = tokens.min(max_chunk);
        let mut normed = vec![0.0f32; chunk_tokens * dim];
        let mut hidden = vec![0.0f32; chunk_tokens * ff];

        for t0 in (0..tokens).step_by(chunk_tokens) {
            let tn = (tokens - t0).min(chunk_tokens);
            let x_slice = &mut x[t0 * dim..(t0 + tn) * dim];
            let n_slice = &mut normed[..tn * dim];
            let h_slice = &mut hidden[..tn * ff];

            self.rms_norm(x_slice, &mlp.norm_gamma, n_slice);
            self.quant_linear(n_slice, &mlp.w1, h_slice, false);
            self.pool.parallel_chunks(h_slice, ff, |_, chunk| {
                gelu_inplace(chunk, self.use_avx2);
            });
            self.quant_linear(h_slice, &mlp.w2, x_slice, true);
        }
    }

    fn rms_norm(&self, x: &[f32], gamma: &[f32], out: &mut [f32]) {
        let dim = gamma.len();
        let use_avx2 = self.use_avx2;
        self.pool.parallel_chunks(out, dim, |r_start, chunk| {
            let rows = chunk.len() / dim;
            for dr in 0..rows {
                let r = r_start + dr;
                let src = &x[r * dim..(r + 1) * dim];
                let dst = &mut chunk[dr * dim..(dr + 1) * dim];
                rms_norm_row(src, gamma, dst, use_avx2);
            }
        });
    }

    fn linear(&self, a: &[f32], w: &LinearWeight, out: &mut [f32], accumulate: bool) {
        match w {
            LinearWeight::Quant(q) => self.quant_linear(a, q, out, accumulate),
            LinearWeight::Dense(d) => self.dense_linear(a, d, out, accumulate),
        }
    }

    fn dense_linear(&self, a: &[f32], w: &DenseWeight, out: &mut [f32], accumulate: bool) {
        let k = w.cols;
        let n = w.rows;
        let use_avx2 = self.use_avx2;
        self.pool.parallel_chunks(out, n, |m_start, out_chunk| {
            let rows = out_chunk.len() / n;
            let a_chunk = &a[m_start * k..(m_start + rows) * k];
            dense_linear_slice(a_chunk, rows, w, out_chunk, accumulate, use_avx2);
        });
    }

    fn quant_linear(&self, a: &[f32], w: &QuantWeight, out: &mut [f32], accumulate: bool) {
        let k = w.cols;
        let n = w.rows;
        let use_avx2 = self.use_avx2;
        self.pool.parallel_chunks(out, n, |m_start, out_chunk| {
            let rows = out_chunk.len() / n;
            let a_chunk = &a[m_start * k..(m_start + rows) * k];
            quant_linear_slice(a_chunk, rows, w, out_chunk, accumulate, use_avx2);
        });
    }
}

// Runs chunked frontend SDPA across `(batch, head)` pairs when `nb < pool.threads`, reusing `qkv_slice` for transpose.
#[allow(clippy::too_many_arguments)]
fn run_chunk_sdpa(
    pool: &WorkerPool,
    use_avx2: bool,
    nb: usize,
    seq_len: usize,
    dim: usize,
    heads: usize,
    qkv_slice: &mut [f32],
    gate_slice: &[f32],
    rope_cos: &[f32],
    rope_sin: &[f32],
    buf_slice: &mut [f32],
) -> bool {
    let ct = nb * seq_len;
    if nb < pool.threads && heads > 1 {
        debug_assert_eq!(dim, heads * HEAD_DIM);
        let bh_stride = seq_len * HEAD_DIM;
        let qkv_ro: &[f32] = qkv_slice;
        pool.parallel_chunks(buf_slice, bh_stride, |bh_start, out_chunk| {
            let count = out_chunk.len() / bh_stride;
            let mut scratch = SdpaScratch::new(seq_len);
            for idx in 0..count {
                let bh = bh_start + idx;
                let b = bh / heads;
                let h = bh % heads;
                let qkv_b = &qkv_ro[b * seq_len * dim * 3..(b + 1) * seq_len * dim * 3];
                let gate_b = &gate_slice[b * seq_len * heads..(b + 1) * seq_len * heads];
                sdpa_head(
                    qkv_b,
                    gate_b,
                    seq_len,
                    dim,
                    heads,
                    h,
                    rope_cos,
                    rope_sin,
                    &mut scratch,
                    use_avx2,
                );
                let dst = &mut out_chunk[idx * bh_stride..(idx + 1) * bh_stride];
                dst.copy_from_slice(&scratch.out[..bh_stride]);
            }
        });
        let head_outs: &[f32] = buf_slice;
        let gated = &mut qkv_slice[..ct * dim];
        pool.parallel_chunks(gated, dim, |t_start, out_chunk| {
            let rows = out_chunk.len() / dim;
            for dt in 0..rows {
                let t = t_start + dt;
                let b = t / seq_len;
                let p = t % seq_len;
                let row = &mut out_chunk[dt * dim..(dt + 1) * dim];
                for h in 0..heads {
                    let src = ((b * heads + h) * seq_len + p) * HEAD_DIM;
                    row[h * HEAD_DIM..(h + 1) * HEAD_DIM]
                        .copy_from_slice(&head_outs[src..src + HEAD_DIM]);
                }
            }
        });
        return true;
    }

    let qkv_ro: &[f32] = qkv_slice;
    pool.parallel_chunks(buf_slice, seq_len * dim, |b_start, out_chunk| {
        let chunk_nb = out_chunk.len() / (seq_len * dim);
        let mut scratch = SdpaScratch::new(seq_len);
        for db in 0..chunk_nb {
            let b = b_start + db;
            let qkv_b = &qkv_ro[b * seq_len * dim * 3..(b + 1) * seq_len * dim * 3];
            let gate_b = &gate_slice[b * seq_len * heads..(b + 1) * seq_len * heads];
            let out_b = &mut out_chunk[db * seq_len * dim..(db + 1) * seq_len * dim];
            for h in 0..heads {
                sdpa_head(
                    qkv_b,
                    gate_b,
                    seq_len,
                    dim,
                    heads,
                    h,
                    rope_cos,
                    rope_sin,
                    &mut scratch,
                    use_avx2,
                );
                for p in 0..seq_len {
                    let dst = p * dim + h * HEAD_DIM;
                    let src = p * HEAD_DIM;
                    out_b[dst..dst + HEAD_DIM].copy_from_slice(&scratch.out[src..src + HEAD_DIM]);
                }
            }
        }
    });
    false
}

fn check_cancel(is_cancelled: &impl Fn() -> bool) -> Result<(), String> {
    if is_cancelled() {
        Err("cancelled".to_owned())
    } else {
        Ok(())
    }
}

fn worker_count() -> usize {
    thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(1, 8)
}

#[cfg(windows)]
fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: GetCurrentThread returns a valid pseudo-handle for this thread.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(not(windows))]
fn lower_thread_priority() {}

fn has_avx2_fma() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

#[derive(Clone, Copy)]
struct Job {
    run: unsafe fn(*const (), usize, *mut f32, usize),
    ctx: *const (),
    start: usize,
    out_ptr: *mut f32,
    out_len: usize,
}

// SAFETY: `ctx` points to `F: Sync`, and each `Job` holds a disjoint mutable slice of `out`
// that stays live until `WaitAll` observes `pending == 0`.
unsafe impl Send for Job {}

struct PoolState {
    shutdown: bool,
    panicked: bool,
    jobs: Vec<Job>,
    next_job: usize,
    pending: usize,
}

type PoolSync = (Mutex<PoolState>, Condvar, Condvar);

/// Decrements `pending` and wakes the caller even if a chunk panics.
struct JobFinish<'a>(&'a PoolSync);

impl Drop for JobFinish<'_> {
    fn drop(&mut self) {
        let (lock, _, done_cv) = self.0;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        if thread::panicking() {
            state.panicked = true;
        }
        state.pending -= 1;
        if state.pending == 0 {
            done_cv.notify_one();
        }
    }
}

/// Blocks until all dispatched jobs finish so stack borrows stay valid even on unwind.
struct WaitAll<'a>(&'a PoolSync);

impl Drop for WaitAll<'_> {
    fn drop(&mut self) {
        let (lock, _, done_cv) = self.0;
        let worker_panicked = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if thread::panicking() {
                let skipped = state.jobs.len().saturating_sub(state.next_job);
                state.next_job = state.jobs.len();
                state.pending -= skipped;
            }
            while state.pending > 0 {
                state = done_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            state.jobs.clear();
            state.next_job = 0;
            std::mem::take(&mut state.panicked)
        };
        if worker_panicked && !thread::panicking() {
            panic!("beat model worker panicked");
        }
    }
}

/// Reusable lowered-priority worker pool for scoped parallel chunk work.
struct WorkerPool {
    dispatch: Mutex<()>,
    shared: Arc<PoolSync>,
    workers: Vec<thread::JoinHandle<()>>,
    threads: usize,
}

impl WorkerPool {
    fn new(threads: usize) -> Self {
        let shared: Arc<PoolSync> = Arc::new((
            Mutex::new(PoolState {
                shutdown: false,
                panicked: false,
                jobs: Vec::new(),
                next_job: 0,
                pending: 0,
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let mut workers = Vec::with_capacity(threads.saturating_sub(1));
        for _ in 1..threads {
            let worker_shared = Arc::clone(&shared);
            if let Ok(handle) = thread::Builder::new()
                .name("beat-infer".into())
                .spawn(move || worker_loop(&worker_shared))
            {
                workers.push(handle);
            }
        }
        let threads = workers.len() + 1;
        Self {
            dispatch: Mutex::new(()),
            shared,
            workers,
            threads,
        }
    }

    /// Splits `out` (in units of `row_stride`) across the calling thread and pool workers.
    fn parallel_chunks<F>(&self, out: &mut [f32], row_stride: usize, f: F)
    where
        F: Fn(usize, &mut [f32]) + Sync,
    {
        let total_rows = out.len() / row_stride;
        if self.threads <= 1 || total_rows <= 1 {
            f(0, out);
            return;
        }
        let _dispatch = self.dispatch.lock().unwrap_or_else(PoisonError::into_inner);
        let active = self.threads.min(total_rows);
        let rows_per = total_rows.div_ceil(active);

        let mut rest = out;
        let mut row = 0;
        let mut first: Option<(usize, &mut [f32])> = None;
        {
            let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.jobs.clear();
            while !rest.is_empty() {
                let take_rows = rows_per.min(rest.len() / row_stride);
                if take_rows == 0 {
                    break;
                }
                let (head, tail) = rest.split_at_mut(take_rows * row_stride);
                rest = tail;
                let start = row;
                row += take_rows;
                if first.is_none() {
                    first = Some((start, head));
                } else {
                    state.jobs.push(Job {
                        run: invoke_chunk::<F>,
                        ctx: std::ptr::from_ref(&f).cast(),
                        start,
                        out_ptr: head.as_mut_ptr(),
                        out_len: head.len(),
                    });
                }
            }
            if state.jobs.is_empty() {
                drop(state);
                if let Some((start, head)) = first {
                    f(start, head);
                }
                return;
            }
            state.pending = state.jobs.len();
            state.next_job = 0;
            state.panicked = false;
        }
        let _wait = WaitAll(&self.shared);
        self.shared.1.notify_all();

        if let Some((start, head)) = first {
            f(start, head);
        }

        while let Some(job) = take_job(&self.shared.0) {
            let _finish = JobFinish(&self.shared);
            // SAFETY: `job` points to a disjoint slice of `out` and live `f`, guarded by `_wait`.
            unsafe {
                (job.run)(job.ctx, job.start, job.out_ptr, job.out_len);
            }
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut state = self.shared.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.shutdown = true;
        }
        self.shared.1.notify_all();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn take_job(lock: &Mutex<PoolState>) -> Option<Job> {
    let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if state.next_job < state.jobs.len() {
        let idx = state.next_job;
        state.next_job += 1;
        Some(state.jobs[idx])
    } else {
        None
    }
}

fn worker_loop(shared: &PoolSync) {
    lower_thread_priority();
    let (lock, work_cv, _) = shared;
    loop {
        let job = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            while state.next_job >= state.jobs.len() && !state.shutdown {
                state = work_cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            }
            if state.next_job < state.jobs.len() {
                let idx = state.next_job;
                state.next_job += 1;
                Some(state.jobs[idx])
            } else {
                None
            }
        };
        let Some(job) = job else {
            return;
        };
        let _finish = JobFinish(shared);
        // SAFETY: `job` comes from the active caller, which waits in `WaitAll` until `pending == 0`.
        unsafe {
            (job.run)(job.ctx, job.start, job.out_ptr, job.out_len);
        }
    }
}

unsafe fn invoke_chunk<F: Fn(usize, &mut [f32]) + Sync>(
    ctx: *const (),
    start: usize,
    out_ptr: *mut f32,
    out_len: usize,
) {
    // SAFETY: caller keeps `f` and disjoint slice `(out_ptr, out_len)` alive until `WaitAll` ends.
    unsafe {
        let f = &*ctx.cast::<F>();
        let slice = std::slice::from_raw_parts_mut(out_ptr, out_len);
        f(start, slice);
    }
}

fn transpose_tf_to_ft(x: &[f32], t_len: usize, f_len: usize, c: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; x.len()];
    for t in 0..t_len {
        for f in 0..f_len {
            let src = (t * f_len + f) * c;
            let dst = (f * t_len + t) * c;
            out[dst..dst + c].copy_from_slice(&x[src..src + c]);
        }
    }
    out
}

fn dense_linear_slice(
    a: &[f32],
    m: usize,
    w: &DenseWeight,
    out: &mut [f32],
    accumulate: bool,
    use_avx2: bool,
) {
    assert!(
        a.len() >= m * w.cols
            && out.len() >= m * w.rows
            && w.weight.len() >= w.rows * w.cols
            && w.bias.as_deref().is_none_or(|b| b.len() >= w.rows)
    );
    #[cfg(target_arch = "x86_64")]
    if use_avx2
        && m > 0
        && w.cols > 0
        && is_x86_feature_detected!("avx2")
        && is_x86_feature_detected!("fma")
    {
        if w.rows.is_multiple_of(16) {
            // SAFETY: AVX2+FMA detected at runtime, `w.rows % 16 == 0`, and slice bounds asserted above.
            unsafe { dense_linear_n16_avx2(a, m, w, out, accumulate) };
            return;
        }
        if w.cols.is_multiple_of(8) {
            // SAFETY: AVX2+FMA detected at runtime, `w.cols % 8 == 0`, and slice bounds asserted above.
            unsafe { dense_linear_dot_avx2(a, m, w, out, accumulate) };
            return;
        }
    }
    let _ = use_avx2;
    dense_linear_scalar(a, m, w, out, accumulate);
}

fn dense_linear_scalar(a: &[f32], m: usize, w: &DenseWeight, out: &mut [f32], accumulate: bool) {
    let k = w.cols;
    let n = w.rows;
    let bias = w.bias.as_deref();
    for r in 0..m {
        let ar = &a[r * k..(r + 1) * k];
        let cr = &mut out[r * n..(r + 1) * n];
        for col in 0..n {
            let wr = &w.weight[col * k..(col + 1) * k];
            let mut sum = bias.map_or(0.0, |b| b[col]);
            for j in 0..k {
                sum += ar[j] * wr[j];
            }
            if accumulate {
                cr[col] += sum;
            } else {
                cr[col] = sum;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn run_b_tile_avx2(
    a: &[f32],
    m: usize,
    k: usize,
    k0: usize,
    kc: usize,
    n: usize,
    n0: usize,
    b_tile: &[[f32; 16]; GEMM_KB],
    out: &mut [f32],
    add_c: bool,
) {
    let mut r = 0;
    while r + 6 <= m {
        // SAFETY: `r + 6 <= m`, `k0 + kc <= k`, `n0 + 16 <= n`, and `b_tile` holds `kc * 16`.
        unsafe {
            gemm_6x16_avx2(
                a.as_ptr().add(r * k + k0),
                k,
                b_tile.as_ptr().cast(),
                16,
                out.as_mut_ptr().add(r * n + n0),
                n,
                kc,
                add_c,
            );
        }
        r += 6;
    }
    while r < m {
        // SAFETY: `r < m`, `k0 + kc <= k`, `n0 + 16 <= n`, and `b_tile` holds `kc * 16`.
        unsafe {
            gemm_1x16_avx2(
                a.as_ptr().add(r * k + k0),
                b_tile.as_ptr().cast(),
                16,
                out.as_mut_ptr().add(r * n + n0),
                kc,
                add_c,
            );
        }
        r += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn add_bias_tile_avx2(out: &mut [f32], m: usize, n: usize, n0: usize, bias: &[f32]) {
    // SAFETY: `n0 + 16 <= n`, `bias` has length `>= n`, and `out` covers `m * n`.
    unsafe {
        let b0 = _mm256_loadu_ps(bias.as_ptr().add(n0));
        let b1 = _mm256_loadu_ps(bias.as_ptr().add(n0 + 8));
        for r in 0..m {
            let dst = out.as_mut_ptr().add(r * n + n0);
            _mm256_storeu_ps(dst, _mm256_add_ps(_mm256_loadu_ps(dst), b0));
            _mm256_storeu_ps(dst.add(8), _mm256_add_ps(_mm256_loadu_ps(dst.add(8)), b1));
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn dense_linear_n16_avx2(
    a: &[f32],
    m: usize,
    w: &DenseWeight,
    out: &mut [f32],
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let tiles = n / 16;
    let bias = w.bias.as_deref();
    let mut b_tile = [[0.0f32; 16]; GEMM_KB];

    for nt in 0..tiles {
        let n0 = nt * 16;
        for k0 in (0..k).step_by(GEMM_KB) {
            let kc = (k - k0).min(GEMM_KB);
            for lane in 0..16 {
                let w_row = &w.weight[(n0 + lane) * k + k0..(n0 + lane) * k + k0 + kc];
                for (b_row, &val) in b_tile[..kc].iter_mut().zip(w_row) {
                    b_row[lane] = val;
                }
            }
            // SAFETY: caller verified AVX2+FMA and slice bounds for `a`, `out`, and `n0 + 16 <= n`.
            unsafe {
                run_b_tile_avx2(a, m, k, k0, kc, n, n0, &b_tile, out, accumulate || k0 > 0);
            }
        }
        if let Some(b) = bias {
            // SAFETY: caller verified AVX2+FMA and `b.len() >= n` with `n0 + 16 <= n`.
            unsafe { add_bias_tile_avx2(out, m, n, n0, b) };
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn dense_linear_dot_avx2(
    a: &[f32],
    m: usize,
    w: &DenseWeight,
    out: &mut [f32],
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let bias = w.bias.as_deref();
    // SAFETY: caller verified AVX2+FMA, `k % 8 == 0`, and slice bounds for `a`, `w`, and `out`.
    unsafe {
        for r in 0..m {
            let ar = a.as_ptr().add(r * k);
            let cr = out.as_mut_ptr().add(r * n);
            for col in 0..n {
                let wr = w.weight.as_ptr().add(col * k);
                let mut acc = _mm256_setzero_ps();
                for j in (0..k).step_by(8) {
                    acc = _mm256_fmadd_ps(
                        _mm256_loadu_ps(ar.add(j)),
                        _mm256_loadu_ps(wr.add(j)),
                        acc,
                    );
                }
                let sum = hsum_f32x8_avx2(acc) + bias.map_or(0.0, |b| b[col]);
                if accumulate {
                    *cr.add(col) += sum;
                } else {
                    *cr.add(col) = sum;
                }
            }
        }
    }
}

fn quant_linear_slice(
    a: &[f32],
    m: usize,
    w: &QuantWeight,
    out: &mut [f32],
    accumulate: bool,
    use_avx2: bool,
) {
    assert!(
        w.rows.is_multiple_of(16)
            && a.len() >= m * w.cols
            && out.len() >= m * w.rows
            && w.data.as_slice().len() >= w.rows * w.cols
            && w.scale.len() >= w.rows
            && w.bias.as_deref().is_none_or(|b| b.len() >= w.rows)
    );
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && m > 0 && w.cols > 0 {
        // SAFETY: `use_avx2` verified AVX2+FMA at runtime and slice bounds are asserted above.
        unsafe { quant_linear_avx2(a, m, w, out, accumulate) };
        return;
    }
    let _ = use_avx2;
    quant_linear_scalar(a, m, w, out, accumulate);
}

fn quant_linear_scalar(a: &[f32], m: usize, w: &QuantWeight, out: &mut [f32], accumulate: bool) {
    let k = w.cols;
    let n = w.rows;
    let data = w.data.as_slice();
    let bias = w.bias.as_deref();
    for r in 0..m {
        let ar = &a[r * k..(r + 1) * k];
        let cr = &mut out[r * n..(r + 1) * n];
        for col in 0..n {
            let wr = &data[col * k..(col + 1) * k];
            let mut sum = 0.0f32;
            for j in 0..k {
                sum += ar[j] * f32::from(wr[j]);
            }
            let val = sum * w.scale[col] + bias.map_or(0.0, |b| b[col]);
            if accumulate {
                cr[col] += val;
            } else {
                cr[col] = val;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn quant_linear_avx2(
    a: &[f32],
    m: usize,
    w: &QuantWeight,
    out: &mut [f32],
    accumulate: bool,
) {
    let k = w.cols;
    let n = w.rows;
    let tiles = n / 16;
    let data = w.data.as_slice();
    let bias = w.bias.as_deref();
    let mut b_tile = [[0.0f32; 16]; GEMM_KB];

    for nt in 0..tiles {
        let n0 = nt * 16;
        for k0 in (0..k).step_by(GEMM_KB) {
            let kc = (k - k0).min(GEMM_KB);
            // SAFETY: `n0 + 16 <= n`, `k0 + kc <= k`, `data` has `n * k`, `scale` has `n`, and `b_tile` holds `kc * 16`.
            unsafe {
                unpack_i8_row_major_avx2(
                    data.as_ptr().add(n0 * k + k0),
                    k,
                    w.scale.as_ptr().add(n0),
                    b_tile.as_mut_ptr().cast(),
                    kc,
                );
                run_b_tile_avx2(a, m, k, k0, kc, n, n0, &b_tile, out, accumulate || k0 > 0);
            }
        }
        if let Some(b) = bias {
            // SAFETY: caller verified AVX2+FMA and `b.len() >= n` with `n0 + 16 <= n`.
            unsafe { add_bias_tile_avx2(out, m, n, n0, b) };
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn unpack_i8_row_major_avx2(
    src: *const i8,
    stride: usize,
    scale: *const f32,
    dst: *mut f32,
    kc: usize,
) {
    // SAFETY: caller ensures `src` covers 16x`kc` with `stride`, `scale` has 16 floats, and `dst` holds `kc * 16`.
    unsafe {
        let s0 = _mm256_loadu_ps(scale);
        let s1 = _mm256_loadu_ps(scale.add(8));
        let mut j = 0;
        while j + 8 <= kc {
            for (half, sv) in [(0, s0), (1, s1)] {
                let lane0 = half * 8;
                let base = src.add(lane0 * stride + j);
                let r0 = _mm_loadl_epi64(base.cast::<__m128i>());
                let r1 = _mm_loadl_epi64(base.add(stride).cast::<__m128i>());
                let r2 = _mm_loadl_epi64(base.add(stride * 2).cast::<__m128i>());
                let r3 = _mm_loadl_epi64(base.add(stride * 3).cast::<__m128i>());
                let r4 = _mm_loadl_epi64(base.add(stride * 4).cast::<__m128i>());
                let r5 = _mm_loadl_epi64(base.add(stride * 5).cast::<__m128i>());
                let r6 = _mm_loadl_epi64(base.add(stride * 6).cast::<__m128i>());
                let r7 = _mm_loadl_epi64(base.add(stride * 7).cast::<__m128i>());

                let t0 = _mm_unpacklo_epi8(r0, r1);
                let t1 = _mm_unpacklo_epi8(r2, r3);
                let t2 = _mm_unpacklo_epi8(r4, r5);
                let t3 = _mm_unpacklo_epi8(r6, r7);

                let u0 = _mm_unpacklo_epi16(t0, t1);
                let u1 = _mm_unpackhi_epi16(t0, t1);
                let u2 = _mm_unpacklo_epi16(t2, t3);
                let u3 = _mm_unpackhi_epi16(t2, t3);

                let c01 = _mm_unpacklo_epi32(u0, u2);
                let c23 = _mm_unpackhi_epi32(u0, u2);
                let c45 = _mm_unpacklo_epi32(u1, u3);
                let c67 = _mm_unpackhi_epi32(u1, u3);

                for (pair, vec) in [c01, c23, c45, c67].into_iter().enumerate() {
                    let col0 = j + pair * 2;
                    let f0 = _mm256_mul_ps(_mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(vec)), sv);
                    let f1 = _mm256_mul_ps(
                        _mm256_cvtepi32_ps(_mm256_cvtepi8_epi32(_mm_unpackhi_epi64(vec, vec))),
                        sv,
                    );
                    _mm256_storeu_ps(dst.add(col0 * 16 + lane0), f0);
                    _mm256_storeu_ps(dst.add((col0 + 1) * 16 + lane0), f1);
                }
            }
            j += 8;
        }
        while j < kc {
            for lane in 0..16 {
                *dst.add(j * 16 + lane) = f32::from(*src.add(lane * stride + j)) * *scale.add(lane);
            }
            j += 1;
        }
    }
}

/// Register-blocked 6x16 AVX2+FMA GEMM microkernel shared by linears, convs, and SDPA.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn gemm_6x16_avx2(
    a_ptr: *const f32,
    a_stride: usize,
    b_ptr: *const f32,
    b_stride: usize,
    c_ptr: *mut f32,
    c_stride: usize,
    kc: usize,
    add_c: bool,
) {
    // SAFETY: caller guarantees valid bounds for 6 rows of A/C and `kc` rows of B (16 wide).
    unsafe {
        let (mut c00, mut c01, mut c10, mut c11, mut c20, mut c21);
        let (mut c30, mut c31, mut c40, mut c41, mut c50, mut c51);
        if add_c {
            c00 = _mm256_loadu_ps(c_ptr);
            c01 = _mm256_loadu_ps(c_ptr.add(8));
            c10 = _mm256_loadu_ps(c_ptr.add(c_stride));
            c11 = _mm256_loadu_ps(c_ptr.add(c_stride + 8));
            c20 = _mm256_loadu_ps(c_ptr.add(c_stride * 2));
            c21 = _mm256_loadu_ps(c_ptr.add(c_stride * 2 + 8));
            c30 = _mm256_loadu_ps(c_ptr.add(c_stride * 3));
            c31 = _mm256_loadu_ps(c_ptr.add(c_stride * 3 + 8));
            c40 = _mm256_loadu_ps(c_ptr.add(c_stride * 4));
            c41 = _mm256_loadu_ps(c_ptr.add(c_stride * 4 + 8));
            c50 = _mm256_loadu_ps(c_ptr.add(c_stride * 5));
            c51 = _mm256_loadu_ps(c_ptr.add(c_stride * 5 + 8));
        } else {
            let z = _mm256_setzero_ps();
            c00 = z;
            c01 = z;
            c10 = z;
            c11 = z;
            c20 = z;
            c21 = z;
            c30 = z;
            c31 = z;
            c40 = z;
            c41 = z;
            c50 = z;
            c51 = z;
        }

        let a0 = a_ptr;
        let a1 = a_ptr.add(a_stride);
        let a2 = a_ptr.add(a_stride * 2);
        let a3 = a_ptr.add(a_stride * 3);
        let a4 = a_ptr.add(a_stride * 4);
        let a5 = a_ptr.add(a_stride * 5);

        for k in 0..kc {
            let bp = b_ptr.add(k * b_stride);
            let b0 = _mm256_loadu_ps(bp);
            let b1 = _mm256_loadu_ps(bp.add(8));

            let v0 = _mm256_broadcast_ss(&*a0.add(k));
            c00 = _mm256_fmadd_ps(v0, b0, c00);
            c01 = _mm256_fmadd_ps(v0, b1, c01);

            let v1 = _mm256_broadcast_ss(&*a1.add(k));
            c10 = _mm256_fmadd_ps(v1, b0, c10);
            c11 = _mm256_fmadd_ps(v1, b1, c11);

            let v2 = _mm256_broadcast_ss(&*a2.add(k));
            c20 = _mm256_fmadd_ps(v2, b0, c20);
            c21 = _mm256_fmadd_ps(v2, b1, c21);

            let v3 = _mm256_broadcast_ss(&*a3.add(k));
            c30 = _mm256_fmadd_ps(v3, b0, c30);
            c31 = _mm256_fmadd_ps(v3, b1, c31);

            let v4 = _mm256_broadcast_ss(&*a4.add(k));
            c40 = _mm256_fmadd_ps(v4, b0, c40);
            c41 = _mm256_fmadd_ps(v4, b1, c41);

            let v5 = _mm256_broadcast_ss(&*a5.add(k));
            c50 = _mm256_fmadd_ps(v5, b0, c50);
            c51 = _mm256_fmadd_ps(v5, b1, c51);
        }

        _mm256_storeu_ps(c_ptr, c00);
        _mm256_storeu_ps(c_ptr.add(8), c01);
        _mm256_storeu_ps(c_ptr.add(c_stride), c10);
        _mm256_storeu_ps(c_ptr.add(c_stride + 8), c11);
        _mm256_storeu_ps(c_ptr.add(c_stride * 2), c20);
        _mm256_storeu_ps(c_ptr.add(c_stride * 2 + 8), c21);
        _mm256_storeu_ps(c_ptr.add(c_stride * 3), c30);
        _mm256_storeu_ps(c_ptr.add(c_stride * 3 + 8), c31);
        _mm256_storeu_ps(c_ptr.add(c_stride * 4), c40);
        _mm256_storeu_ps(c_ptr.add(c_stride * 4 + 8), c41);
        _mm256_storeu_ps(c_ptr.add(c_stride * 5), c50);
        _mm256_storeu_ps(c_ptr.add(c_stride * 5 + 8), c51);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn gemm_1x16_avx2(
    a_ptr: *const f32,
    b_ptr: *const f32,
    b_stride: usize,
    c_ptr: *mut f32,
    kc: usize,
    add_c: bool,
) {
    // SAFETY: caller guarantees valid bounds for 1 row of A (`kc`), B (`kc` x 16), and C (16).
    unsafe {
        let (mut c0, mut c1) = if add_c {
            (_mm256_loadu_ps(c_ptr), _mm256_loadu_ps(c_ptr.add(8)))
        } else {
            (_mm256_setzero_ps(), _mm256_setzero_ps())
        };
        for k in 0..kc {
            let bp = b_ptr.add(k * b_stride);
            let v = _mm256_broadcast_ss(&*a_ptr.add(k));
            c0 = _mm256_fmadd_ps(v, _mm256_loadu_ps(bp), c0);
            c1 = _mm256_fmadd_ps(v, _mm256_loadu_ps(bp.add(8)), c1);
        }
        _mm256_storeu_ps(c_ptr, c0);
        _mm256_storeu_ps(c_ptr.add(8), c1);
    }
}

struct SdpaScratch {
    q: Vec<f32>,
    k_packed: Vec<f32>,
    v: Vec<f32>,
    out: Vec<f32>,
}

impl SdpaScratch {
    fn new(seq_len: usize) -> Self {
        let k_tiles = seq_len.div_ceil(16);
        Self {
            q: vec![0.0; seq_len * HEAD_DIM],
            k_packed: vec![0.0; k_tiles * HEAD_DIM * 16],
            v: vec![0.0; seq_len * HEAD_DIM],
            out: vec![0.0; seq_len * HEAD_DIM],
        }
    }
}

/// Extracts one head with interleaved RoPE and runs Flash-style online SDPA + head gating.
#[allow(clippy::too_many_arguments)]
fn sdpa_head(
    qkv_b: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    dim: usize,
    heads: usize,
    h: usize,
    rope_cos: &[f32],
    rope_sin: &[f32],
    scratch: &mut SdpaScratch,
    use_avx2: bool,
) {
    let scale = 1.0 / (HEAD_DIM as f32).sqrt();
    let k_tiles = seq_len.div_ceil(16);
    // Zero the final K tile in case `seq_len` isn't a multiple of 16.
    let last_tile = (k_tiles - 1) * HEAD_DIM * 16;
    scratch.k_packed[last_tile..last_tile + HEAD_DIM * 16].fill(0.0);

    for p in 0..seq_len {
        let base = p * 3 * dim;
        let q_src = &qkv_b[base + h * HEAD_DIM..base + (h + 1) * HEAD_DIM];
        let k_src = &qkv_b[base + dim + h * HEAD_DIM..base + dim + (h + 1) * HEAD_DIM];
        let v_src = &qkv_b[base + 2 * dim + h * HEAD_DIM..base + 2 * dim + (h + 1) * HEAD_DIM];
        let cos = &rope_cos[p * HEAD_DIM..(p + 1) * HEAD_DIM];
        let sin = &rope_sin[p * HEAD_DIM..(p + 1) * HEAD_DIM];

        let q_dst = &mut scratch.q[p * HEAD_DIM..(p + 1) * HEAD_DIM];
        let kt = p / 16;
        let lane = p % 16;
        let kp_base = kt * HEAD_DIM * 16 + lane;

        // Interleaved RoPE pairs `(2i, 2i+1)` -> `(x0*c - x1*s, x1*c + x0*s)`.
        for i in 0..(HEAD_DIM / 2) {
            let d0 = 2 * i;
            let d1 = d0 + 1;
            let c = cos[d0];
            let s = sin[d0];

            let q0 = q_src[d0];
            let q1 = q_src[d1];
            q_dst[d0] = q0 * c - q1 * s;
            q_dst[d1] = q1 * c + q0 * s;

            let k0 = k_src[d0];
            let k1 = k_src[d1];
            scratch.k_packed[kp_base + d0 * 16] = (k0 * c - k1 * s) * scale;
            scratch.k_packed[kp_base + d1 * 16] = (k1 * c + k0 * s) * scale;
        }
        scratch.v[p * HEAD_DIM..(p + 1) * HEAD_DIM].copy_from_slice(v_src);
    }

    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        // SAFETY: `use_avx2` is only true when AVX2 and FMA were detected at runtime.
        unsafe {
            sdpa_core_avx2(
                &scratch.q,
                &scratch.k_packed,
                &scratch.v,
                gate_b,
                seq_len,
                heads,
                h,
                &mut scratch.out,
            );
        }
        return;
    }
    let _ = use_avx2;
    sdpa_core_scalar(
        &scratch.q,
        &scratch.k_packed,
        &scratch.v,
        gate_b,
        seq_len,
        heads,
        h,
        &mut scratch.out,
    );
}

#[allow(clippy::too_many_arguments)]
fn sdpa_core_scalar(
    q: &[f32],
    k_packed: &[f32],
    v: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    heads: usize,
    h: usize,
    out: &mut [f32],
) {
    let mut scores = [0.0f32; SDPA_BK];
    for qi in 0..seq_len {
        let qr = &q[qi * HEAD_DIM..(qi + 1) * HEAD_DIM];
        let mut m = f32::NEG_INFINITY;
        let mut l = 0.0f32;
        let mut acc = [0.0f32; HEAD_DIM];

        for k0 in (0..seq_len).step_by(SDPA_BK) {
            let bk = (seq_len - k0).min(SDPA_BK);
            let mut blk_max = f32::NEG_INFINITY;
            for (j, slot) in scores.iter_mut().enumerate().take(bk) {
                let kp_idx = k0 + j;
                let kt = kp_idx / 16;
                let lane = kp_idx % 16;
                let base = kt * HEAD_DIM * 16 + lane;
                let mut dot = 0.0f32;
                for d in 0..HEAD_DIM {
                    dot += qr[d] * k_packed[base + d * 16];
                }
                *slot = dot;
                if dot > blk_max {
                    blk_max = dot;
                }
            }

            let m_new = m.max(blk_max);
            let alpha = if m.is_finite() {
                (m - m_new).exp()
            } else {
                0.0
            };
            for a in &mut acc {
                *a *= alpha;
            }
            l *= alpha;

            for j in 0..bk {
                let p = (scores[j] - m_new).exp();
                l += p;
                let vr = &v[(k0 + j) * HEAD_DIM..(k0 + j + 1) * HEAD_DIM];
                for d in 0..HEAD_DIM {
                    acc[d] += p * vr[d];
                }
            }
            m = m_new;
        }

        let mult = gate_b[qi * heads + h] / l;
        let dst = &mut out[qi * HEAD_DIM..(qi + 1) * HEAD_DIM];
        for d in 0..HEAD_DIM {
            dst[d] = acc[d] * mult;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[allow(clippy::too_many_arguments)]
unsafe fn sdpa_core_avx2(
    q: &[f32],
    k_packed: &[f32],
    v: &[f32],
    gate_b: &[f32],
    seq_len: usize,
    heads: usize,
    h: usize,
    out: &mut [f32],
) {
    let mut scores = [[0.0f32; SDPA_BK]; 6];
    let mut acc = [[0.0f32; HEAD_DIM]; 6];

    for q0 in (0..seq_len).step_by(6) {
        let mr = (seq_len - q0).min(6);
        let mut m = [f32::NEG_INFINITY; 6];
        let mut l = [0.0f32; 6];
        for row in &mut acc[..mr] {
            *row = [0.0; HEAD_DIM];
        }

        for k0 in (0..seq_len).step_by(SDPA_BK) {
            let bk = (seq_len - k0).min(SDPA_BK);
            let panels = bk.div_ceil(16);

            // 1. Q[mr, 32] @ K_packed[bk, 32]^T -> scores[mr, bk].
            for p in 0..panels {
                let kp_off = (k0 / 16 + p) * HEAD_DIM * 16;
                if mr == 6 {
                    // SAFETY: `q0 + 6 <= seq_len`, `kp_off` within `k_packed`, `scores` is 6x64.
                    unsafe {
                        gemm_6x16_avx2(
                            q.as_ptr().add(q0 * HEAD_DIM),
                            HEAD_DIM,
                            k_packed.as_ptr().add(kp_off),
                            16,
                            scores.as_mut_ptr().cast::<f32>().add(p * 16),
                            SDPA_BK,
                            HEAD_DIM,
                            false,
                        );
                    }
                } else {
                    for (r, score_row) in scores.iter_mut().enumerate().take(mr) {
                        // SAFETY: `q0 + r < seq_len`, `r < 6`, `p * 16 + 16 <= SDPA_BK`.
                        unsafe {
                            gemm_1x16_avx2(
                                q.as_ptr().add((q0 + r) * HEAD_DIM),
                                k_packed.as_ptr().add(kp_off),
                                16,
                                score_row.as_mut_ptr().add(p * 16),
                                HEAD_DIM,
                                false,
                            );
                        }
                    }
                }
            }

            // 2. Online softmax per query row with vectorised exp.
            for r in 0..mr {
                let row = &mut scores[r];
                let mut blk_max = f32::NEG_INFINITY;
                for &s in &row[..bk] {
                    if s > blk_max {
                        blk_max = s;
                    }
                }
                let m_new = m[r].max(blk_max);
                let alpha = if m[r].is_finite() {
                    (m[r] - m_new).exp()
                } else {
                    0.0
                };
                // SAFETY: `acc[r]` holds 32 floats (4 AVX2 vectors).
                unsafe {
                    let av = _mm256_set1_ps(alpha);
                    let ap = acc[r].as_mut_ptr();
                    for chunk in 0..4 {
                        let p = ap.add(chunk * 8);
                        _mm256_storeu_ps(p, _mm256_mul_ps(_mm256_loadu_ps(p), av));
                    }
                }
                l[r] *= alpha;

                let mut sum_p = 0.0f32;
                let mut j = 0;
                // SAFETY: `j + 8 <= bk <= SDPA_BK`.
                unsafe {
                    let mv = _mm256_set1_ps(m_new);
                    let mut sum_v = _mm256_setzero_ps();
                    while j + 8 <= bk {
                        let ptr = row.as_mut_ptr().add(j);
                        let e = exp_f32x8_avx2(_mm256_sub_ps(_mm256_loadu_ps(ptr), mv));
                        _mm256_storeu_ps(ptr, e);
                        sum_v = _mm256_add_ps(sum_v, e);
                        j += 8;
                    }
                    sum_p += hsum_f32x8_avx2(sum_v);
                }
                while j < bk {
                    let e = (row[j] - m_new).exp();
                    row[j] = e;
                    sum_p += e;
                    j += 1;
                }
                l[r] += sum_p;
                m[r] = m_new;
            }

            // 3. acc[mr, 32] += P[mr, bk] @ V[k0..k0+bk, 32] (two 16-col halves).
            let v_ptr = v.as_ptr().wrapping_add(k0 * HEAD_DIM);
            if mr == 6 {
                // SAFETY: `scores` is 6x64 with `bk <= 64`, `v` covers `k0 + bk <= seq_len` rows of 32.
                unsafe {
                    gemm_6x16_avx2(
                        scores.as_ptr().cast(),
                        SDPA_BK,
                        v_ptr,
                        HEAD_DIM,
                        acc.as_mut_ptr().cast(),
                        HEAD_DIM,
                        bk,
                        true,
                    );
                    gemm_6x16_avx2(
                        scores.as_ptr().cast(),
                        SDPA_BK,
                        v_ptr.add(16),
                        HEAD_DIM,
                        acc.as_mut_ptr().cast::<f32>().add(16),
                        HEAD_DIM,
                        bk,
                        true,
                    );
                }
            } else {
                for r in 0..mr {
                    // SAFETY: single row within `r < 6`, `v_ptr` covers `bk` rows of 32.
                    unsafe {
                        gemm_1x16_avx2(
                            scores[r].as_ptr(),
                            v_ptr,
                            HEAD_DIM,
                            acc[r].as_mut_ptr(),
                            bk,
                            true,
                        );
                        gemm_1x16_avx2(
                            scores[r].as_ptr(),
                            v_ptr.add(16),
                            HEAD_DIM,
                            acc[r].as_mut_ptr().add(16),
                            bk,
                            true,
                        );
                    }
                }
            }
        }

        // 4. Normalise by `l` and apply head sigmoid gate.
        for r in 0..mr {
            let qi = q0 + r;
            let mult = gate_b[qi * heads + h] / l[r];
            // SAFETY: `acc[r]` and `out[qi * 32..]` each hold 32 floats.
            unsafe {
                let mv = _mm256_set1_ps(mult);
                let sp = acc[r].as_ptr();
                let dp = out.as_mut_ptr().add(qi * HEAD_DIM);
                for chunk in 0..4 {
                    let v = _mm256_mul_ps(_mm256_loadu_ps(sp.add(chunk * 8)), mv);
                    _mm256_storeu_ps(dp.add(chunk * 8), v);
                }
            }
        }
    }
}

fn rms_norm_row(x: &[f32], gamma: &[f32], out: &mut [f32], use_avx2: bool) {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 && x.len().is_multiple_of(8) {
        // SAFETY: `use_avx2` verified AVX2+FMA at runtime and length is a multiple of 8.
        unsafe { rms_norm_row_avx2(x, gamma, out) };
        return;
    }
    let _ = use_avx2;
    rms_norm_row_scalar(x, gamma, out);
}

fn rms_norm_row_scalar(x: &[f32], gamma: &[f32], out: &mut [f32]) {
    let dim = x.len();
    let mut sum_sq = 0.0f32;
    for &v in x {
        sum_sq += v * v;
    }
    let scale = if sum_sq > 0.0 {
        (dim as f32).sqrt() / sum_sq.sqrt().max(1e-12)
    } else {
        0.0
    };
    for i in 0..dim {
        out[i] = x[i] * scale * gamma[i];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn rms_norm_row_avx2(x: &[f32], gamma: &[f32], out: &mut [f32]) {
    let dim = x.len();
    // SAFETY: caller ensures `x`, `gamma`, `out` all have identical length divisible by 8.
    unsafe {
        let mut acc = _mm256_setzero_ps();
        let xp = x.as_ptr();
        for i in (0..dim).step_by(8) {
            let v = _mm256_loadu_ps(xp.add(i));
            acc = _mm256_fmadd_ps(v, v, acc);
        }
        let sum_sq = hsum_f32x8_avx2(acc);
        let scale = if sum_sq > 0.0 {
            (dim as f32).sqrt() / sum_sq.sqrt().max(1e-12)
        } else {
            0.0
        };
        let sv = _mm256_set1_ps(scale);
        let gp = gamma.as_ptr();
        let op = out.as_mut_ptr();
        for i in (0..dim).step_by(8) {
            let v = _mm256_loadu_ps(xp.add(i));
            let g = _mm256_loadu_ps(gp.add(i));
            _mm256_storeu_ps(op.add(i), _mm256_mul_ps(_mm256_mul_ps(v, sv), g));
        }
    }
}

fn gelu_inplace(xs: &mut [f32], use_avx2: bool) {
    #[cfg(target_arch = "x86_64")]
    if use_avx2 {
        // SAFETY: `use_avx2` verified AVX2+FMA at runtime.
        unsafe { gelu_inplace_avx2(xs) };
        return;
    }
    let _ = use_avx2;
    for x in xs {
        *x = gelu_scalar(*x);
    }
}

/// Exact GELU via Abramowitz & Stegun 7.1.26 (`< 1.5e-7` max error).
fn gelu_scalar(x: f32) -> f32 {
    let z = x * std::f32::consts::FRAC_1_SQRT_2;
    let a = z.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * a);
    let poly = t
        * (0.254_829_6
            + t * (-0.284_496_74 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
    let erf_abs = 1.0 - poly * (-a * a).exp();
    let erf = if z >= 0.0 { erf_abs } else { -erf_abs };
    0.5 * x * (1.0 + erf)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn gelu_inplace_avx2(xs: &mut [f32]) {
    let n = xs.len();
    let mut i = 0;
    // SAFETY: loops only while `i + 8 <= n`.
    unsafe {
        let half = _mm256_set1_ps(0.5);
        let one = _mm256_set1_ps(1.0);
        let inv_sqrt2 = _mm256_set1_ps(std::f32::consts::FRAC_1_SQRT_2);
        let sign_mask = _mm256_set1_ps(-0.0);
        let p = _mm256_set1_ps(0.327_591_1);
        let a1 = _mm256_set1_ps(0.254_829_6);
        let a2 = _mm256_set1_ps(-0.284_496_74);
        let a3 = _mm256_set1_ps(1.421_413_7);
        let a4 = _mm256_set1_ps(-1.453_152);
        let a5 = _mm256_set1_ps(1.061_405_4);
        let ptr = xs.as_mut_ptr();

        while i + 8 <= n {
            let x = _mm256_loadu_ps(ptr.add(i));
            let z = _mm256_mul_ps(x, inv_sqrt2);
            let sign = _mm256_and_ps(z, sign_mask);
            let a = _mm256_andnot_ps(sign_mask, z);
            let t = _mm256_div_ps(one, _mm256_fmadd_ps(p, a, one));
            let poly = _mm256_fmadd_ps(a5, t, a4);
            let poly = _mm256_fmadd_ps(poly, t, a3);
            let poly = _mm256_fmadd_ps(poly, t, a2);
            let poly = _mm256_fmadd_ps(poly, t, a1);
            let poly = _mm256_mul_ps(poly, t);
            let neg_a2 = _mm256_xor_ps(_mm256_mul_ps(a, a), sign_mask);
            let erf_abs = _mm256_fnmadd_ps(poly, exp_f32x8_avx2(neg_a2), one);
            let erf = _mm256_or_ps(erf_abs, sign);
            let y = _mm256_mul_ps(_mm256_mul_ps(half, x), _mm256_add_ps(one, erf));
            _mm256_storeu_ps(ptr.add(i), y);
            i += 8;
        }
    }
    while i < n {
        xs[i] = gelu_scalar(xs[i]);
        i += 1;
    }
}

/// Fast AVX2 `exp(x)` accurate to `< 2e-7` relative error; flushes `< -87` cleanly to 0.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
#[inline]
unsafe fn exp_f32x8_avx2(x: __m256) -> __m256 {
    let min_x = _mm256_set1_ps(-87.336_54);
    let max_x = _mm256_set1_ps(88.376_26);
    let alive = _mm256_cmp_ps::<_CMP_GT_OQ>(x, min_x);
    let xc = _mm256_min_ps(_mm256_max_ps(x, min_x), max_x);

    let log2e = _mm256_set1_ps(std::f32::consts::LOG2_E);
    let ln2_hi = _mm256_set1_ps(0.693_145_75);
    let ln2_lo = _mm256_set1_ps(1.428_606_8e-6);

    let fx = _mm256_round_ps::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(_mm256_mul_ps(
        xc, log2e,
    ));
    let r = _mm256_fnmadd_ps(fx, ln2_lo, _mm256_fnmadd_ps(fx, ln2_hi, xc));

    // Degree-6 Taylor polynomial on `|r| <= ln(2)/2`.
    let c6 = _mm256_set1_ps(1.0 / 720.0);
    let c5 = _mm256_set1_ps(1.0 / 120.0);
    let c4 = _mm256_set1_ps(1.0 / 24.0);
    let c3 = _mm256_set1_ps(1.0 / 6.0);
    let c2 = _mm256_set1_ps(0.5);
    let one = _mm256_set1_ps(1.0);

    let p = _mm256_fmadd_ps(c6, r, c5);
    let p = _mm256_fmadd_ps(p, r, c4);
    let p = _mm256_fmadd_ps(p, r, c3);
    let p = _mm256_fmadd_ps(p, r, c2);
    let p = _mm256_fmadd_ps(p, r, one);
    let p = _mm256_fmadd_ps(p, r, one);

    let n = _mm256_cvtps_epi32(fx);
    let pow2n = _mm256_castsi256_ps(_mm256_slli_epi32::<23>(_mm256_add_epi32(
        n,
        _mm256_set1_epi32(127),
    )));
    _mm256_and_ps(_mm256_mul_ps(p, pow2n), alive)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hsum_f32x8_avx2(v: __m256) -> f32 {
    let hi = _mm256_extractf128_ps::<1>(v);
    let lo = _mm256_castps256_ps128(v);
    let s4 = _mm_add_ps(lo, hi);
    let s2 = _mm_add_ps(s4, _mm_movehl_ps(s4, s4));
    let s1 = _mm_add_ss(s2, _mm_shuffle_ps::<1>(s2, s2));
    _mm_cvtss_f32(s1)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::beat_model::weights::WeightData;

    fn pseudo_vec(len: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((s >> 8) as f32 / 8_388_608.0) - 1.0
            })
            .collect()
    }

    #[test]
    fn avx2_quant_linear_matches_scalar_across_odd_shapes() {
        if !has_avx2_fma() {
            return;
        }
        for (m, k, n, has_bias) in [
            (1, 16, 16, true),
            (3, 7, 16, false),
            (5, 32, 32, true),
            (7, 64, 48, false),
            (49, 260, 32, true),
            (55, 17, 64, true),
            (100, 300, 32, false),
        ] {
            let a = pseudo_vec(m * k, 11);
            let raw: Vec<i8> = (0..n * k)
                .map(|i| (((i * 37 + 13) % 251) as i32 - 125) as i8)
                .collect();
            let scale: Vec<f32> = (0..n).map(|i| 0.005 + (i as f32) * 0.0003).collect();
            let w = QuantWeight {
                rows: n,
                cols: k,
                data: WeightData::Owned(raw),
                scale,
                bias: has_bias.then(|| pseudo_vec(n, 29)),
            };
            for acc in [false, true] {
                let mut out_scalar = pseudo_vec(m * n, 7);
                let mut out_avx2 = out_scalar.clone();
                quant_linear_scalar(&a, m, &w, &mut out_scalar, acc);
                quant_linear_slice(&a, m, &w, &mut out_avx2, acc, true);
                for (i, (&s, &v)) in out_scalar.iter().zip(&out_avx2).enumerate() {
                    assert!(
                        (s - v).abs() < 1e-4,
                        "mismatch m={m} k={k} n={n} acc={acc} idx={i}: scalar={s} avx2={v}"
                    );
                }
            }
        }
    }

    #[test]
    fn avx2_sdpa_and_activations_match_scalar() {
        if !has_avx2_fma() {
            return;
        }
        // RMSNorm
        for dim in [32, 64, 128, 512] {
            let x = pseudo_vec(dim, 3);
            let g = pseudo_vec(dim, 5);
            let mut s = vec![0.0; dim];
            let mut v = vec![0.0; dim];
            rms_norm_row_scalar(&x, &g, &mut s);
            rms_norm_row(&x, &g, &mut v, true);
            for (a, b) in s.iter().zip(&v) {
                assert!((a - b).abs() < 1e-5, "rmsnorm {a} vs {b}");
            }
        }

        // Exact GELU (including odd tail length)
        let xs: Vec<f32> = (-60..=60).map(|i| i as f32 * 0.1).collect();
        let mut s = xs.clone();
        let mut v = xs;
        gelu_inplace(&mut s, false);
        gelu_inplace(&mut v, true);
        for (a, b) in s.iter().zip(&v) {
            assert!((a - b).abs() < 1e-5, "gelu {a} vs {b}");
        }

        // SDPA across odd/unaligned sequence lengths
        for seq_len in [7, 17, 65, 130] {
            let heads = 2;
            let dim = heads * HEAD_DIM;
            let qkv = pseudo_vec(seq_len * 3 * dim, 41);
            let gates: Vec<f32> = pseudo_vec(seq_len * heads, 53)
                .into_iter()
                .map(|g| 1.0 / (1.0 + (-g).exp()))
                .collect();
            let mut cos = vec![0.0; seq_len * HEAD_DIM];
            let mut sin = vec![0.0; seq_len * HEAD_DIM];
            for p in 0..seq_len {
                for i in 0..HEAD_DIM / 2 {
                    let freq = 10_000.0_f32.powf(-2.0 * i as f32 / HEAD_DIM as f32);
                    let ang = p as f32 * freq;
                    cos[p * HEAD_DIM + 2 * i] = ang.cos();
                    cos[p * HEAD_DIM + 2 * i + 1] = ang.cos();
                    sin[p * HEAD_DIM + 2 * i] = ang.sin();
                    sin[p * HEAD_DIM + 2 * i + 1] = ang.sin();
                }
            }
            let mut s_scratch = SdpaScratch::new(seq_len);
            let mut v_scratch = SdpaScratch::new(seq_len);
            sdpa_head(
                &qkv,
                &gates,
                seq_len,
                dim,
                heads,
                1,
                &cos,
                &sin,
                &mut s_scratch,
                false,
            );
            sdpa_head(
                &qkv,
                &gates,
                seq_len,
                dim,
                heads,
                1,
                &cos,
                &sin,
                &mut v_scratch,
                true,
            );
            for (i, (&a, &b)) in s_scratch.out.iter().zip(&v_scratch.out).enumerate() {
                assert!(
                    (a - b).abs() < 1e-4,
                    "sdpa seq_len={seq_len} idx={i}: scalar={a} avx2={b}"
                );
            }
        }
    }

    /// Generates a 30 s 120 BPM 4/4 chord + drum track at `sr` Hz.
    pub(in crate::beat_model) fn synthetic_120bpm_audio(sr: usize) -> Vec<f32> {
        let n_samples = sr * 30;
        let mut audio = vec![0.0f32; n_samples];

        // 120 BPM = 0.5 s/beat; accented downbeat every 4th beat (2.0 s).
        let beat_samples = sr / 2;
        let mut rng = 0x1234_5678_u32;
        let mut next_noise = || -> f32 {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((rng >> 8) as f32 / 8_388_608.0) - 1.0
        };

        // 4/4 bass/chord roots changing every bar (C2, G1, A1, F1) so bar 1 is unambiguous.
        const ROOTS: [f64; 4] = [65.41, 49.00, 55.00, 43.65];
        let bar_samples = beat_samples * 4;
        for bar in 0..15 {
            let start = bar * bar_samples;
            let dur = bar_samples.min(n_samples.saturating_sub(start));
            let root = ROOTS[bar % ROOTS.len()];
            let fifth = root * 1.5;
            let third = root * 2.5;
            for i in 0..dur {
                let t = i as f64 / sr as f64;
                let env = (1.0 - (-t * 40.0).exp()) * (-t * 1.2).exp();
                let chord = (2.0 * std::f64::consts::PI * root * t).sin() * 0.28
                    + (2.0 * std::f64::consts::PI * (root * 2.0) * t).sin() * 0.16
                    + (2.0 * std::f64::consts::PI * fifth * 2.0 * t).sin() * 0.12
                    + (2.0 * std::f64::consts::PI * third * 2.0 * t).sin() * 0.10;
                audio[start + i] += (chord * env) as f32;
            }
        }

        for beat in 0..60 {
            let start = beat * beat_samples;
            let is_downbeat = beat % 4 == 0;
            // Kick drum on beats 0, 2; snare on beats 1, 3; crash cymbal on bar start (beat 0).
            let is_kick = beat % 2 == 0;
            let dur = (sr / 3).min(n_samples.saturating_sub(start));
            let mut phase = 0.0f64;
            for i in 0..dur {
                let t = i as f64 / sr as f64;
                let s = if is_kick {
                    let f = 45.0 + 110.0 * (-t * 35.0).exp();
                    phase += 2.0 * std::f64::consts::PI * f / sr as f64;
                    let amp = if is_downbeat { 0.9 } else { 0.65 };
                    let kick = (phase.sin() as f32) * (-t as f32 * 14.0).exp() * amp;
                    let crash = if is_downbeat {
                        next_noise() * (-t as f32 * 6.0).exp() * 0.25
                    } else {
                        0.0
                    };
                    kick + crash
                } else {
                    let body = (2.0 * std::f64::consts::PI * 190.0 * t).sin() as f32
                        * (-t as f32 * 24.0).exp()
                        * 0.32;
                    let snap = next_noise() * (-t as f32 * 30.0).exp() * 0.48;
                    body + snap
                };
                audio[start + i] += s;
            }
            // Eighth-note hi-hat.
            let hat_start = start + beat_samples / 2;
            let hat_dur = (sr / 25).min(n_samples.saturating_sub(hat_start));
            let mut prev = 0.0f32;
            for i in 0..hat_dur {
                let t = i as f32 / sr as f32;
                let n = next_noise();
                let hp = n - prev;
                prev = n;
                audio[hat_start + i] += hp * (-t * 80.0).exp() * 0.12;
            }
        }
        audio
    }

    /// Feeds the synthetic 120 BPM track through `BeatMel` to build the model input.
    fn synthetic_120bpm_mel() -> Vec<f32> {
        let mut mel = crate::audio::BeatMel::new(22_050.0, crate::audio::BeatMel::SECONDS).unwrap();
        mel.add(&synthetic_120bpm_audio(22_050), 1);
        mel.finish();
        mel.window(0)
    }

    #[test]
    fn worker_pool_reuses_threads_across_repeated_calls() {
        let pool = WorkerPool::new(4);
        for rows in [1, 2, 7, 100] {
            let stride = 8;
            let mut out = vec![0.0f32; rows * stride];
            pool.parallel_chunks(&mut out, stride, |r_start, chunk| {
                let count = chunk.len() / stride;
                for dr in 0..count {
                    let r = r_start + dr;
                    for c in 0..stride {
                        chunk[dr * stride + c] = (r * stride + c) as f32;
                    }
                }
            });
            for (i, &v) in out.iter().enumerate() {
                assert_eq!(v, i as f32);
            }
        }
    }

    #[test]
    fn avx2_dense_linear_matches_scalar_across_shapes() {
        if !has_avx2_fma() {
            return;
        }
        for (m, k, n, has_bias) in [
            (1, 32, 1, true),
            (7, 32, 32, false),
            (13, 512, 2, true),
            (19, 260, 32, true),
            (55, 64, 48, false),
            (5, 17, 32, true),
        ] {
            let a = pseudo_vec(m * k, 17);
            let w = DenseWeight {
                rows: n,
                cols: k,
                weight: pseudo_vec(n * k, 23),
                bias: has_bias.then(|| pseudo_vec(n, 31)),
            };
            for acc in [false, true] {
                let mut out_scalar = pseudo_vec(m * n, 9);
                let mut out_avx2 = out_scalar.clone();
                dense_linear_scalar(&a, m, &w, &mut out_scalar, acc);
                dense_linear_slice(&a, m, &w, &mut out_avx2, acc, true);
                for (i, (&s, &v)) in out_scalar.iter().zip(&out_avx2).enumerate() {
                    assert!(
                        (s - v).abs() < 1e-4,
                        "mismatch m={m} k={k} n={n} acc={acc} idx={i}: scalar={s} avx2={v}"
                    );
                }
            }
        }
    }

    #[test]
    fn real_weights_track_120bpm_beats_and_downbeats() {
        let Some(path) = std::env::var_os("LILY_BEAT_MODEL_PATH")
            .map(std::path::PathBuf::from)
            .or_else(crate::beat_model::installed)
        else {
            return;
        };
        if !path.is_file() {
            return;
        }
        let load_start = std::time::Instant::now();
        let model = Model::load(&path).expect("real weight.bin loads");
        let load_ms = load_start.elapsed().as_millis();

        let mel = synthetic_120bpm_mel();
        let run_start = std::time::Instant::now();
        let (beats, downbeats) = model.predict(&mel, || false).expect("inference succeeds");
        let run_ms = run_start.elapsed().as_millis();

        assert_eq!(beats.len(), WINDOW_FRAMES);
        assert_eq!(downbeats.len(), WINDOW_FRAMES);

        // Find local maxima above logit 0 (probability > 0.5) in the interior `[50..1450]`.
        let find_peaks = |xs: &[f32], min_sep: usize| -> Vec<usize> {
            let mut peaks = Vec::new();
            for i in 50..1450 {
                if xs[i] > 0.0 && xs[i] >= xs[i - 1] && xs[i] > xs[i + 1] {
                    if let Some(&last) = peaks.last()
                        && i - last < min_sep
                    {
                        if xs[i] > xs[last] {
                            *peaks.last_mut().unwrap() = i;
                        }
                        continue;
                    }
                    peaks.push(i);
                }
            }
            peaks
        };

        let beat_peaks = find_peaks(&beats, 10);
        let db_peaks = find_peaks(&downbeats, 40);
        let max_beat = beats.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let max_db = downbeats.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        eprintln!(
            "BeatThis! real-weight test: load={load_ms} ms, infer={run_ms} ms (avx2={}, threads={}), \
             beat_peaks={} (max_logit={max_beat:.2}), downbeat_peaks={} (max_logit={max_db:.2})",
            model.use_avx2,
            model.pool.threads,
            beat_peaks.len(),
            db_peaks.len()
        );

        assert!(
            beat_peaks.len() >= 50,
            "expected ~56 beat peaks, got {}: {:?}",
            beat_peaks.len(),
            &beat_peaks[..beat_peaks.len().min(12)]
        );
        for w in beat_peaks.windows(2) {
            let diff = w[1] - w[0];
            assert!(
                (24..=26).contains(&diff),
                "beat interval {diff} not 25±1 between {} and {}",
                w[0],
                w[1]
            );
        }

        assert!(
            db_peaks.len() >= 12,
            "expected ~14 downbeat peaks, got {}: {:?}",
            db_peaks.len(),
            &db_peaks[..db_peaks.len().min(10)]
        );
        for w in db_peaks.windows(2) {
            let diff = w[1] - w[0];
            assert!(
                (99..=101).contains(&diff),
                "downbeat interval {diff} not 100±1 between {} and {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn chunk_sdpa_batch_head_split_matches_batch_parallel_exactly() {
        let (nb, seq_len, heads) = (2, 17, 4);
        let dim = heads * HEAD_DIM;
        let ct = nb * seq_len;
        let qkv_orig = pseudo_vec(ct * dim * 3, 71);
        let gates: Vec<f32> = pseudo_vec(ct * heads, 73)
            .into_iter()
            .map(|g| 1.0 / (1.0 + (-g).exp()))
            .collect();
        let mut cos = vec![0.0; seq_len * HEAD_DIM];
        let mut sin = vec![0.0; seq_len * HEAD_DIM];
        for p in 0..seq_len {
            for i in 0..HEAD_DIM / 2 {
                let ang = p as f32 * 10_000.0_f32.powf(-2.0 * i as f32 / HEAD_DIM as f32);
                cos[p * HEAD_DIM + 2 * i] = ang.cos();
                cos[p * HEAD_DIM + 2 * i + 1] = ang.cos();
                sin[p * HEAD_DIM + 2 * i] = ang.sin();
                sin[p * HEAD_DIM + 2 * i + 1] = ang.sin();
            }
        }
        let mut qkv_ref = qkv_orig.clone();
        let mut buf_ref = vec![0.0; ct * dim];
        let in_qkv_ref = run_chunk_sdpa(
            &WorkerPool::new(1),
            has_avx2_fma(),
            nb,
            seq_len,
            dim,
            heads,
            &mut qkv_ref,
            &gates,
            &cos,
            &sin,
            &mut buf_ref,
        );
        assert!(!in_qkv_ref);

        let mut qkv_par = qkv_orig;
        let mut buf_par = vec![0.0; ct * dim];
        let in_qkv_par = run_chunk_sdpa(
            &WorkerPool::new(4),
            has_avx2_fma(),
            nb,
            seq_len,
            dim,
            heads,
            &mut qkv_par,
            &gates,
            &cos,
            &sin,
            &mut buf_par,
        );
        assert!(in_qkv_par);
        assert_eq!(&qkv_par[..ct * dim], &buf_ref[..]);
    }
}
