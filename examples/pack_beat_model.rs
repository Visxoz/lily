//! Packs the Beat This! (`final0` int8) Core ML `weight.bin` into Lily's mapped `lily-beat-v1.bin`.
//!
//! `cargo run --example pack_beat_model -- <weight.bin> <out.bin>`

use std::{env, fs, ops::Range};

use sha2::{Digest, Sha256};

const BLOB_COUNT: u32 = 207;
const BLOB_VERSION: u32 = 2;
const BLOB_SENTINEL: u32 = 0xDEAD_BEEF;
const DTYPE_FP16: u32 = 1;
const DTYPE_INT8: u32 = 4;
const BANDS: usize = 128;
const WINDOW_FRAMES: usize = 1500;

// Not stored in `weight.bin`, so the packed file carries them as real tensors.
const STEM_BN_EPS: f32 = 1.001_358e-5;
const B0_ATTNF_GATES_BIAS: [f32; 1] = [-0.040_222_168];
const B0_ATTNT_GATES_BIAS: [f32; 1] = [0.073_303_22];
const B1_ATTNF_GATES_BIAS: [f32; 2] = [-0.066_223_145, -0.063_049_32];
const B1_ATTNT_GATES_BIAS: [f32; 2] = [0.038_238_525, 0.045_074_463];
const B2_ATTNF_GATES_BIAS: [f32; 4] = [-0.120_544_43, -0.086_120_605, -0.071_350_1, -0.088_134_766];
const B2_ATTNT_GATES_BIAS: [f32; 4] = [0.070_861_82, 0.036_926_27, -0.003_536_224_4, 0.020_629_883];
const HEAD_BIAS: [f32; 2] = [0.023_941_04, -0.034_332_275];

fn main() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [input, output] = args.as_slice() else {
        return Err("usage: pack_beat_model <weight.bin> <out.bin>".into());
    };
    let src = fs::read(input).map_err(|e| format!("couldn't read {input}: {e}"))?;
    let out = pack(&src)?;
    fs::write(output, &out).map_err(|e| format!("couldn't write {output}: {e}"))?;
    println!("{} bytes", out.len());
    println!("sha256 {:x}", Sha256::digest(&out));
    Ok(())
}

// Walks the blobs in file order and writes each tensor in that same order.
fn pack(src: &[u8]) -> Result<Vec<u8>, String> {
    if src.len() < 64
        || u32::from_le_bytes(src[0..4].try_into().unwrap()) != BLOB_COUNT
        || u32::from_le_bytes(src[4..8].try_into().unwrap()) != BLOB_VERSION
    {
        return Err("unexpected weight.bin header".into());
    }
    let mut out = b"LILYBEAT".to_vec();
    out.extend_from_slice(&1u32.to_le_bytes());
    out.resize(64, 0);
    let mut p = Packer {
        src,
        pos: 64,
        index: 0,
        out,
    };

    // Fold stem bn1d into scale and shift.
    let bn_mean = p.fp16(BANDS)?;
    let bn_var = p.fp16(BANDS)?;
    let bn_gamma = p.fp16(BANDS)?;
    let bn_beta = p.fp16(BANDS)?;
    let (mut scale, mut shift) = (Vec::with_capacity(BANDS), Vec::with_capacity(BANDS));
    for c in 0..BANDS {
        let s = bn_gamma[c] / (bn_var[c] + STEM_BN_EPS).sqrt();
        scale.push(s);
        shift.push(bn_beta[c] - bn_mean[c] * s);
    }
    p.put_f32(&scale);
    p.put_f32(&shift);

    // Stem conv weight `[32, 1, 4, 3]` -> `[32, 3, 4]`.
    let stem_raw = p.fp16(32 * 4 * 3)?;
    let mut stem = vec![0.0; 32 * 3 * 4];
    for co in 0..32 {
        for kf in 0..4 {
            for kt in 0..3 {
                stem[(co * 3 + kt) * 4 + kf] = stem_raw[(co * 4 + kf) * 3 + kt];
            }
        }
    }
    p.put_f32(&stem);
    p.f32s(32)?;

    // Frontend block 0 (C=32, F=32, H=1): time RoPE sits inside attnt.
    p.f32s(32)?;
    p.quant(96, 32, false)?;
    p.zero(96)?;
    p.f32s(32 * 32)?;
    p.f32s(32 * 32)?;
    p.dense(1, 32, Some(&B0_ATTNF_GATES_BIAS))?;
    p.dense(32, 32, None)?;
    p.zero(32)?;
    p.mlp(32)?;
    p.f32s(32)?;
    p.quant(96, 32, false)?;
    p.zero(96)?;
    p.dequant_rows(WINDOW_FRAMES, 32)?;
    p.dequant_rows(WINDOW_FRAMES, 32)?;
    p.dense(1, 32, Some(&B0_ATTNT_GATES_BIAS))?;
    p.dense(32, 32, None)?;
    p.zero(32)?;
    p.mlp(32)?;
    p.downsample(64, 32)?;

    p.frontend_block(16, 64, 2, &B1_ATTNF_GATES_BIAS, &B1_ATTNT_GATES_BIAS, true)?;
    p.frontend_block(8, 128, 4, &B2_ATTNF_GATES_BIAS, &B2_ATTNT_GATES_BIAS, false)?;
    p.quant(512, 1024, true)?;

    for layer in 0..6 {
        p.f32s(512)?;
        p.quant(1536, 512, false)?;
        if layer == 0 {
            p.zero(1536)?;
        }
        p.quant(16, 512, true)?;
        p.quant(512, 512, false)?;
        if layer == 0 {
            p.zero(512)?;
        }
        p.mlp(512)?;
    }

    p.f32s(512)?;
    p.dense(2, 512, Some(&HEAD_BIAS))?;

    if p.index != BLOB_COUNT || p.pos != src.len() {
        return Err(format!(
            "stopped at blob {}/{BLOB_COUNT}, byte {}/{}",
            p.index,
            p.pos,
            src.len()
        ));
    }
    Ok(p.out)
}

struct Packer<'a> {
    src: &'a [u8],
    pos: usize,
    index: u32,
    out: Vec<u8>,
}

impl Packer<'_> {
    // Checks the next blob's 64-byte metadata and returns its payload range.
    fn blob(&mut self, dtype: u32, len: usize) -> Result<Range<usize>, String> {
        let meta = self
            .src
            .get(self.pos..self.pos + 64)
            .ok_or_else(|| format!("blob {} metadata runs past EOF", self.index))?;
        let u32_at = |i: usize| u32::from_le_bytes(meta[i..i + 4].try_into().unwrap());
        let u64_at = |i: usize| u64::from_le_bytes(meta[i..i + 8].try_into().unwrap());
        let offset = self.pos + 64;
        if u32_at(0) != BLOB_SENTINEL
            || u32_at(4) != dtype
            || u64_at(8) != len as u64
            || u64_at(16) != offset as u64
        {
            return Err(format!("blob {} isn't the expected tensor", self.index));
        }
        let end = (offset + len).next_multiple_of(64);
        if end > self.src.len() {
            return Err(format!("blob {} runs past EOF", self.index));
        }
        self.pos = end;
        self.index += 1;
        Ok(offset..offset + len)
    }

    fn fp16(&mut self, len: usize) -> Result<Vec<f32>, String> {
        let r = self.blob(DTYPE_FP16, len * 2)?;
        Ok(self.src[r]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| f16_to_f32(u16::from_le_bytes(b)))
            .collect())
    }

    // Biases that are all zero are dropped rather than stored.
    fn zero(&mut self, len: usize) -> Result<(), String> {
        let r = self.blob(DTYPE_FP16, len * 2)?;
        if self.src[r].iter().any(|&b| b != 0) {
            return Err(format!("blob {} should be a zero bias", self.index - 1));
        }
        Ok(())
    }

    fn put(&mut self, bytes: &[u8]) {
        self.out.extend_from_slice(bytes);
        self.out.resize(self.out.len().next_multiple_of(64), 0);
    }

    fn put_f32(&mut self, v: &[f32]) {
        self.put(&v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>());
    }

    fn f32s(&mut self, len: usize) -> Result<(), String> {
        let v = self.fp16(len)?;
        self.put_f32(&v);
        Ok(())
    }

    fn quant(&mut self, rows: usize, cols: usize, bias: bool) -> Result<(), String> {
        let src = self.src;
        let r = self.blob(DTYPE_INT8, rows * cols)?;
        self.put(&tile16(&src[r], cols));
        self.f32s(rows)?;
        if bias {
            self.f32s(rows)?;
        }
        Ok(())
    }

    fn dense(&mut self, rows: usize, cols: usize, bias: Option<&[f32]>) -> Result<(), String> {
        self.f32s(rows * cols)?;
        if let Some(b) = bias {
            self.put_f32(b);
        }
        Ok(())
    }

    fn dequant_rows(&mut self, rows: usize, cols: usize) -> Result<(), String> {
        let src = self.src;
        let r = self.blob(DTYPE_INT8, rows * cols)?;
        let scale = self.fp16(rows)?;
        let mut out = Vec::with_capacity(rows * cols);
        for (row, bytes) in src[r].chunks_exact(cols).enumerate() {
            let s = scale[row];
            out.extend(bytes.iter().map(|&b| (b as i8) as f32 * s));
        }
        self.put_f32(&out);
        Ok(())
    }

    // Permutes `[c_out, c_in, 2, 3]` into `[c_out, 2, 3, c_in]` for GEMM, then tiles it.
    fn downsample(&mut self, c_out: usize, c_in: usize) -> Result<(), String> {
        let src = self.src;
        let k = 6 * c_in;
        let r = self.blob(DTYPE_INT8, c_out * k)?;
        let mut permuted = vec![0u8; c_out * k];
        for (src_row, dst_row) in src[r].chunks_exact(k).zip(permuted.chunks_exact_mut(k)) {
            for kf in 0..2 {
                for kt in 0..3 {
                    for ci in 0..c_in {
                        dst_row[(kf * 3 + kt) * c_in + ci] = src_row[(ci * 2 + kf) * 3 + kt];
                    }
                }
            }
        }
        self.put(&tile16(&permuted, k));
        self.f32s(c_out)?;
        self.f32s(c_out)
    }

    fn mlp(&mut self, dim: usize) -> Result<(), String> {
        self.f32s(dim)?;
        self.quant(dim * 4, dim, true)?;
        self.quant(dim, dim * 4, true)
    }

    fn frontend_block(
        &mut self,
        freq_bins: usize,
        dim: usize,
        heads: usize,
        attnf_gates_bias: &[f32],
        attnt_gates_bias: &[f32],
        attnt_out_zero_bias: bool,
    ) -> Result<(), String> {
        self.f32s(dim)?;
        self.quant(dim * 3, dim, false)?;
        self.zero(dim * 3)?;
        self.f32s(freq_bins * 32)?;
        self.f32s(freq_bins * 32)?;
        self.dense(heads, dim, Some(attnf_gates_bias))?;
        self.quant(dim, dim, false)?;
        self.zero(dim)?;
        self.mlp(dim)?;
        self.f32s(dim)?;
        self.quant(dim * 3, dim, false)?;
        self.dense(heads, dim, Some(attnt_gates_bias))?;
        self.quant(dim, dim, false)?;
        if attnt_out_zero_bias {
            self.zero(dim)?;
        }
        self.mlp(dim)?;
        self.downsample(dim * 2, dim)
    }
}

// Row-major `[rows, cols]` to `[rows / 16, cols, 16]`, so the GEMM unpack reads one stream.
fn tile16(data: &[u8], cols: usize) -> Vec<u8> {
    assert!(
        data.len().is_multiple_of(16 * cols),
        "rows aren't a multiple of 16"
    );
    let mut out = Vec::with_capacity(data.len());
    for tile in data.chunks_exact(16 * cols) {
        for c in 0..cols {
            out.extend((0..16).map(|lane| tile[lane * cols + c]));
        }
    }
    out
}

// Bit-exact IEEE-754 binary16 to binary32 conversion.
fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as u32;
    let frac = (bits & 0x03FF) as u32;
    if exp == 0 {
        if frac == 0 {
            f32::from_bits(sign)
        } else {
            let val = (frac as f32) * (1.0 / 16_777_216.0);
            if sign != 0 { -val } else { val }
        }
    } else if exp == 31 {
        f32::from_bits(sign | 0x7F80_0000 | (frac << 13))
    } else {
        f32::from_bits(sign | ((exp + 112) << 23) | (frac << 13))
    }
}
