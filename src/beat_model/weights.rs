//! MILBlob loader and packed weight layout for Beat This! (`final0` int8).

use std::{fs, path::Path};

use super::{BANDS, DOWNLOAD_BYTES, WINDOW_FRAMES};

const BLOB_COUNT: u32 = 207;
const BLOB_VERSION: u32 = 2;
const BLOB_SENTINEL: u32 = 0xDEAD_BEEF;
const DTYPE_FP16: u32 = 1;
const DTYPE_INT8: u32 = 4;

const STEM_BN_EPS: f32 = 1.001_358e-5;
const B0_ATTNF_GATES_BIAS: [f32; 1] = [-0.040_222_168];
const B0_ATTNT_GATES_BIAS: [f32; 1] = [0.073_303_22];
const B1_ATTNF_GATES_BIAS: [f32; 2] = [-0.066_223_145, -0.063_049_32];
const B1_ATTNT_GATES_BIAS: [f32; 2] = [0.038_238_525, 0.045_074_463];
const B2_ATTNF_GATES_BIAS: [f32; 4] = [-0.120_544_43, -0.086_120_605, -0.071_350_1, -0.088_134_766];
const B2_ATTNT_GATES_BIAS: [f32; 4] = [0.070_861_82, 0.036_926_27, -0.003_536_224_4, 0.020_629_883];
const HEAD_BIAS: [f32; 2] = [0.023_941_04, -0.034_332_275];

/// Int8 matrix packed in `[rows / 16, cols, 16]` panels for AVX2 microkernels.
pub(crate) struct QuantWeight {
    pub rows: usize,
    pub cols: usize,
    pub packed: Vec<i8>,
    pub scale: Vec<f32>,
    pub bias: Option<Vec<f32>>,
}

/// Small unquantised matrix in row-major `[rows, cols]` order.
pub(crate) struct DenseWeight {
    pub rows: usize,
    pub cols: usize,
    pub weight: Vec<f32>,
    pub bias: Option<Vec<f32>>,
}

pub(crate) enum LinearWeight {
    Quant(QuantWeight),
    Dense(DenseWeight),
}

pub(crate) struct AttnWeights {
    pub norm_gamma: Vec<f32>,
    pub qkv: QuantWeight,
    pub gates: LinearWeight,
    pub out: LinearWeight,
}

pub(crate) struct MlpWeights {
    pub norm_gamma: Vec<f32>,
    pub w1: QuantWeight,
    pub w2: QuantWeight,
}

pub(crate) struct FrontendBlock {
    pub freq_bins: usize,
    pub dim: usize,
    pub heads: usize,
    pub rope_cos: Vec<f32>,
    pub rope_sin: Vec<f32>,
    pub attnf: AttnWeights,
    pub fff: MlpWeights,
    pub attnt: AttnWeights,
    pub fft: MlpWeights,
    pub downsample: QuantWeight,
}

pub(crate) struct TransformerBlock {
    pub attn: AttnWeights,
    pub mlp: MlpWeights,
}

pub(crate) struct Weights {
    pub stem_bn_scale: Vec<f32>,
    pub stem_bn_shift: Vec<f32>,
    /// Permuted to `[out_ch=32, kt=3, kf=4]` for contiguous mel reads.
    pub stem_conv_w: Vec<f32>,
    pub stem_conv_b: Vec<f32>,
    pub time_rope_cos: Vec<f32>,
    pub time_rope_sin: Vec<f32>,
    pub frontend: [FrontendBlock; 3],
    pub frontend_linear: QuantWeight,
    pub transformer: [TransformerBlock; 6],
    pub final_norm_gamma: Vec<f32>,
    pub head: DenseWeight,
}

impl Weights {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let data = fs::read(path).map_err(|e| format!("couldn't read weights: {e}"))?;
        if data.len() as u64 != DOWNLOAD_BYTES {
            return Err(format!(
                "expected {DOWNLOAD_BYTES} weight bytes, got {}",
                data.len()
            ));
        }
        let mut r = BlobReader::new(&data)?;

        // Fold stem bn1d into scale/shift once at load time.
        let bn_mean = r.read_fp16(BANDS)?;
        let bn_var = r.read_fp16(BANDS)?;
        let bn_gamma = r.read_fp16(BANDS)?;
        let bn_beta = r.read_fp16(BANDS)?;
        let mut stem_bn_scale = Vec::with_capacity(BANDS);
        let mut stem_bn_shift = Vec::with_capacity(BANDS);
        for c in 0..BANDS {
            let s = bn_gamma[c] / (bn_var[c] + STEM_BN_EPS).sqrt();
            stem_bn_scale.push(s);
            stem_bn_shift.push(bn_beta[c] - bn_mean[c] * s);
        }

        // Stem conv weight `[32, 1, 4, 3]` -> `[32, 3, 4]`.
        let stem_raw = r.read_fp16(32 * 4 * 3)?;
        let mut stem_conv_w = vec![0.0; 32 * 3 * 4];
        for co in 0..32 {
            for kf in 0..4 {
                for kt in 0..3 {
                    stem_conv_w[(co * 3 + kt) * 4 + kf] = stem_raw[(co * 4 + kf) * 3 + kt];
                }
            }
        }
        let stem_conv_b = r.read_fp16(32)?;

        // Frontend block 0 (C=32, F=32, H=1): time RoPE sits inside attnt.
        let b0_attnf_norm = r.read_fp16(32)?;
        let b0_attnf_qkv = r.read_quant_linear(96, 32, false)?;
        r.skip_zero_fp16(96)?;
        let b0_cos = r.read_fp16(32 * 32)?;
        let b0_sin = r.read_fp16(32 * 32)?;
        let b0_attnf_gates = LinearWeight::Dense(DenseWeight {
            rows: 1,
            cols: 32,
            weight: r.read_fp16(32)?,
            bias: Some(B0_ATTNF_GATES_BIAS.to_vec()),
        });
        let b0_attnf_out = LinearWeight::Dense(DenseWeight {
            rows: 32,
            cols: 32,
            weight: r.read_fp16(32 * 32)?,
            bias: None,
        });
        r.skip_zero_fp16(32)?;
        let b0_fff = r.read_mlp(32)?;

        let b0_attnt_norm = r.read_fp16(32)?;
        let b0_attnt_qkv = r.read_quant_linear(96, 32, false)?;
        r.skip_zero_fp16(96)?;
        let time_rope_cos = r.read_dequant_rows(WINDOW_FRAMES, 32)?;
        let time_rope_sin = r.read_dequant_rows(WINDOW_FRAMES, 32)?;
        let b0_attnt_gates = LinearWeight::Dense(DenseWeight {
            rows: 1,
            cols: 32,
            weight: r.read_fp16(32)?,
            bias: Some(B0_ATTNT_GATES_BIAS.to_vec()),
        });
        let b0_attnt_out = LinearWeight::Dense(DenseWeight {
            rows: 32,
            cols: 32,
            weight: r.read_fp16(32 * 32)?,
            bias: None,
        });
        r.skip_zero_fp16(32)?;
        let b0_fft = r.read_mlp(32)?;
        let b0_down = r.read_downsample_conv(64, 32)?;

        let block0 = FrontendBlock {
            freq_bins: 32,
            dim: 32,
            heads: 1,
            rope_cos: b0_cos,
            rope_sin: b0_sin,
            attnf: AttnWeights {
                norm_gamma: b0_attnf_norm,
                qkv: b0_attnf_qkv,
                gates: b0_attnf_gates,
                out: b0_attnf_out,
            },
            fff: b0_fff,
            attnt: AttnWeights {
                norm_gamma: b0_attnt_norm,
                qkv: b0_attnt_qkv,
                gates: b0_attnt_gates,
                out: b0_attnt_out,
            },
            fft: b0_fft,
            downsample: b0_down,
        };

        // Frontend block 1 (C=64, F=16, H=2) and block 2 (C=128, F=8, H=4).
        let block1 =
            r.read_frontend_block(16, 64, 2, &B1_ATTNF_GATES_BIAS, &B1_ATTNT_GATES_BIAS, true)?;
        let block2 =
            r.read_frontend_block(8, 128, 4, &B2_ATTNF_GATES_BIAS, &B2_ATTNT_GATES_BIAS, false)?;

        let frontend_linear = r.read_quant_linear(512, 1024, true)?;

        let mut tf_vec = Vec::with_capacity(6);
        for layer in 0..6 {
            let norm_gamma = r.read_fp16(512)?;
            let qkv = r.read_quant_linear(1536, 512, false)?;
            if layer == 0 {
                r.skip_zero_fp16(1536)?;
            }
            let gates = LinearWeight::Quant(r.read_quant_linear(16, 512, true)?);
            let out = LinearWeight::Quant(r.read_quant_linear(512, 512, false)?);
            if layer == 0 {
                r.skip_zero_fp16(512)?;
            }
            let mlp = r.read_mlp(512)?;
            tf_vec.push(TransformerBlock {
                attn: AttnWeights {
                    norm_gamma,
                    qkv,
                    gates,
                    out,
                },
                mlp,
            });
        }
        let transformer: [TransformerBlock; 6] = tf_vec
            .try_into()
            .map_err(|_| "unexpected transformer block count".to_owned())?;

        let final_norm_gamma = r.read_fp16(512)?;
        let head = DenseWeight {
            rows: 2,
            cols: 512,
            weight: r.read_fp16(2 * 512)?,
            bias: Some(HEAD_BIAS.to_vec()),
        };

        r.finish()?;

        Ok(Self {
            stem_bn_scale,
            stem_bn_shift,
            stem_conv_w,
            stem_conv_b,
            time_rope_cos,
            time_rope_sin,
            frontend: [block0, block1, block2],
            frontend_linear,
            transformer,
            final_norm_gamma,
            head,
        })
    }
}

struct BlobReader<'a> {
    data: &'a [u8],
    pos: usize,
    index: u32,
}

impl<'a> BlobReader<'a> {
    fn new(data: &'a [u8]) -> Result<Self, String> {
        if data.len() < 64 {
            return Err("weights file too small for header".into());
        }
        let count = u32::from_le_bytes(data[0..4].try_into().unwrap());
        let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
        if count != BLOB_COUNT || version != BLOB_VERSION {
            return Err(format!(
                "unexpected MILBlob header: count={count}, version={version}"
            ));
        }
        Ok(Self {
            data,
            pos: 64,
            index: 0,
        })
    }

    fn next_blob(
        &mut self,
        expected_dtype: u32,
        expected_bytes: usize,
    ) -> Result<&'a [u8], String> {
        if self.pos + 64 > self.data.len() {
            return Err(format!("truncated blob metadata at index {}", self.index));
        }
        let h = &self.data[self.pos..self.pos + 64];
        let sentinel = u32::from_le_bytes(h[0..4].try_into().unwrap());
        let dtype = u32::from_le_bytes(h[4..8].try_into().unwrap());
        let size = u64::from_le_bytes(h[8..16].try_into().unwrap()) as usize;
        let offset = u64::from_le_bytes(h[16..24].try_into().unwrap()) as usize;
        if sentinel != BLOB_SENTINEL {
            return Err(format!(
                "bad blob sentinel at index {}: {sentinel:#x}",
                self.index
            ));
        }
        if dtype != expected_dtype || size != expected_bytes || offset != self.pos + 64 {
            return Err(format!(
                "blob {} mismatch: dtype={dtype} (want {expected_dtype}), size={size} (want {expected_bytes})",
                self.index
            ));
        }
        let end = offset.checked_add(size).ok_or("blob offset overflow")?;
        if end > self.data.len() {
            return Err(format!("blob {} runs past EOF", self.index));
        }
        self.pos = (end + 63) & !63;
        self.index += 1;
        Ok(&self.data[offset..end])
    }

    fn read_fp16(&mut self, len: usize) -> Result<Vec<f32>, String> {
        let raw = self.next_blob(DTYPE_FP16, len * 2)?;
        Ok(raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| f16_to_f32(u16::from_le_bytes(b)))
            .collect())
    }

    fn skip_zero_fp16(&mut self, len: usize) -> Result<(), String> {
        let raw = self.next_blob(DTYPE_FP16, len * 2)?;
        if raw.iter().any(|&b| b != 0) {
            return Err(format!(
                "expected zero bias at blob {}, found non-zero bytes",
                self.index - 1
            ));
        }
        Ok(())
    }

    fn read_i8(&mut self, len: usize) -> Result<&'a [u8], String> {
        self.next_blob(DTYPE_INT8, len)
    }

    fn read_dequant_rows(&mut self, rows: usize, cols: usize) -> Result<Vec<f32>, String> {
        let raw = self.read_i8(rows * cols)?;
        let scale = self.read_fp16(rows)?;
        let mut out = Vec::with_capacity(rows * cols);
        for (r, row) in raw.chunks_exact(cols).enumerate() {
            let s = scale[r];
            for &b in row {
                out.push((b as i8) as f32 * s);
            }
        }
        Ok(out)
    }

    fn read_quant_linear(
        &mut self,
        rows: usize,
        cols: usize,
        has_bias: bool,
    ) -> Result<QuantWeight, String> {
        debug_assert_eq!(rows % 16, 0);
        let raw = self.read_i8(rows * cols)?;
        let scale = self.read_fp16(rows)?;
        let bias = if has_bias {
            Some(self.read_fp16(rows)?)
        } else {
            None
        };
        Ok(QuantWeight {
            rows,
            cols,
            packed: pack_i8_n16(raw, rows, cols),
            scale,
            bias,
        })
    }

    /// Permutes `[c_out, c_in, 2, 3]` into `[c_out, 2, 3, c_in]` and packs for GEMM.
    fn read_downsample_conv(&mut self, c_out: usize, c_in: usize) -> Result<QuantWeight, String> {
        debug_assert_eq!(c_out % 16, 0);
        let k = 6 * c_in;
        let raw = self.read_i8(c_out * k)?;
        let scale = self.read_fp16(c_out)?;
        let bias = self.read_fp16(c_out)?;
        let tiles = c_out / 16;
        let mut packed = vec![0i8; c_out * k];
        for nt in 0..tiles {
            for j in 0..16 {
                let co = nt * 16 + j;
                for kf in 0..2 {
                    for kt in 0..3 {
                        for ci in 0..c_in {
                            let src = ((co * c_in + ci) * 2 + kf) * 3 + kt;
                            let col = (kf * 3 + kt) * c_in + ci;
                            packed[(nt * k + col) * 16 + j] = raw[src] as i8;
                        }
                    }
                }
            }
        }
        Ok(QuantWeight {
            rows: c_out,
            cols: k,
            packed,
            scale,
            bias: Some(bias),
        })
    }

    fn read_mlp(&mut self, dim: usize) -> Result<MlpWeights, String> {
        let norm_gamma = self.read_fp16(dim)?;
        let w1 = self.read_quant_linear(dim * 4, dim, true)?;
        let w2 = self.read_quant_linear(dim, dim * 4, true)?;
        Ok(MlpWeights { norm_gamma, w1, w2 })
    }

    fn read_frontend_block(
        &mut self,
        freq_bins: usize,
        dim: usize,
        heads: usize,
        attnf_gates_bias: &[f32],
        attnt_gates_bias: &[f32],
        attnt_has_out_zero_bias: bool,
    ) -> Result<FrontendBlock, String> {
        let attnf_norm = self.read_fp16(dim)?;
        let attnf_qkv = self.read_quant_linear(dim * 3, dim, false)?;
        self.skip_zero_fp16(dim * 3)?;
        let rope_cos = self.read_fp16(freq_bins * 32)?;
        let rope_sin = self.read_fp16(freq_bins * 32)?;
        let attnf_gates = LinearWeight::Dense(DenseWeight {
            rows: heads,
            cols: dim,
            weight: self.read_fp16(heads * dim)?,
            bias: Some(attnf_gates_bias.to_vec()),
        });
        let attnf_out = LinearWeight::Quant(self.read_quant_linear(dim, dim, false)?);
        self.skip_zero_fp16(dim)?;
        let fff = self.read_mlp(dim)?;

        let attnt_norm = self.read_fp16(dim)?;
        let attnt_qkv = self.read_quant_linear(dim * 3, dim, false)?;
        let attnt_gates = LinearWeight::Dense(DenseWeight {
            rows: heads,
            cols: dim,
            weight: self.read_fp16(heads * dim)?,
            bias: Some(attnt_gates_bias.to_vec()),
        });
        let attnt_out = LinearWeight::Quant(self.read_quant_linear(dim, dim, false)?);
        if attnt_has_out_zero_bias {
            self.skip_zero_fp16(dim)?;
        }
        let fft = self.read_mlp(dim)?;
        let downsample = self.read_downsample_conv(dim * 2, dim)?;

        Ok(FrontendBlock {
            freq_bins,
            dim,
            heads,
            rope_cos,
            rope_sin,
            attnf: AttnWeights {
                norm_gamma: attnf_norm,
                qkv: attnf_qkv,
                gates: attnf_gates,
                out: attnf_out,
            },
            fff,
            attnt: AttnWeights {
                norm_gamma: attnt_norm,
                qkv: attnt_qkv,
                gates: attnt_gates,
                out: attnt_out,
            },
            fft,
            downsample,
        })
    }

    fn finish(self) -> Result<(), String> {
        if self.index != BLOB_COUNT || self.pos != self.data.len() {
            return Err(format!(
                "weights did not finish cleanly: blob {}/{BLOB_COUNT}, byte {}/{}",
                self.index,
                self.pos,
                self.data.len()
            ));
        }
        Ok(())
    }
}

/// Packs row-major `[rows, cols]` signed bytes into `[rows / 16, cols, 16]`.
pub(crate) fn pack_i8_n16(raw: &[u8], rows: usize, cols: usize) -> Vec<i8> {
    let tiles = rows / 16;
    let mut packed = vec![0i8; rows * cols];
    for nt in 0..tiles {
        for c in 0..cols {
            let dst = (nt * cols + c) * 16;
            for j in 0..16 {
                packed[dst + j] = raw[(nt * 16 + j) * cols + c] as i8;
            }
        }
    }
    packed
}

/// Bit-exact IEEE-754 binary16 to binary32 conversion.
pub(crate) fn f16_to_f32(bits: u16) -> f32 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_conversion_matches_ieee_edge_cases() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert!(f16_to_f32(0x8000).is_sign_negative() && f16_to_f32(0x8000) == 0.0);
        assert_eq!(f16_to_f32(0x3C00), 1.0);
        assert_eq!(f16_to_f32(0xBC00), -1.0);
        assert_eq!(f16_to_f32(0x3E00), 1.5);
        assert_eq!(f16_to_f32(0x0001), 2.0_f32.powi(-24));
        assert_eq!(f16_to_f32(0x7C00), f32::INFINITY);
        assert!(f16_to_f32(0x7E00).is_nan());
    }
}
