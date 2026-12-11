//! MILBlob loader and row-major mapped weights for Beat This! (`final0` int8).

use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::Path,
    ptr,
    sync::Arc,
};

use windows_sys::Win32::{
    Foundation::CloseHandle,
    Storage::FileSystem::FILE_SHARE_READ,
    System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
        PAGE_READONLY, UnmapViewOfFile,
    },
};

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

// Read-only Windows file mapping that keeps the view alive without private commit.
pub(crate) struct ReadOnlyMapping {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    _file: File,
}

// SAFETY: the mapped view is read-only and stays immutable until dropped.
unsafe impl Send for ReadOnlyMapping {}

// SAFETY: concurrent reads from a read-only mapped view are data-race free.
unsafe impl Sync for ReadOnlyMapping {}

impl ReadOnlyMapping {
    fn open(path: &Path, expected_len: u64) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .map_err(|e| format!("couldn't read weights: {e}"))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("couldn't read weights: {e}"))?
            .len();
        if file_len != expected_len {
            return Err(format!(
                "expected {expected_len} weight bytes, got {file_len}"
            ));
        }
        let len =
            isize::try_from(file_len).map_err(|_| "weights file too large".to_owned())? as usize;
        if len == 0 {
            return Err("weights file is empty".into());
        }
        // SAFETY: `file` is an open handle and null pointers request default unnamed mapping.
        let mapping = unsafe {
            CreateFileMappingW(
                file.as_raw_handle(),
                ptr::null(),
                PAGE_READONLY,
                0,
                0,
                ptr::null(),
            )
        };
        if mapping.is_null() {
            return Err(format!(
                "couldn't create weights mapping: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `mapping` is a valid read-only section covering `len` bytes.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        let map_err = view.Value.is_null().then(io::Error::last_os_error);
        // SAFETY: `mapping` is owned here and Windows keeps the section alive while mapped.
        unsafe { CloseHandle(mapping) };
        if let Some(err) = map_err {
            return Err(format!("couldn't map weights view: {err}"));
        }
        Ok(Self {
            view,
            len,
            _file: file,
        })
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: `view.Value` is non-null and mapped read-only for `self.len` bytes while `_file` blocks writers.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast::<u8>().cast_const(), self.len) }
    }

    fn as_i8_slice(&self, offset: usize, len: usize) -> &[i8] {
        assert!(offset.checked_add(len).is_some_and(|end| end <= self.len));
        // SAFETY: range is bounds-checked inside the read-only view and `i8` has alignment 1.
        unsafe {
            std::slice::from_raw_parts(self.view.Value.cast::<i8>().cast_const().add(offset), len)
        }
    }
}

impl Drop for ReadOnlyMapping {
    fn drop(&mut self) {
        // SAFETY: `self.view` came from `MapViewOfFile` and is unmapped once here.
        unsafe { UnmapViewOfFile(self.view) };
    }
}

pub(crate) enum WeightData {
    Mapped {
        map: Arc<ReadOnlyMapping>,
        offset: usize,
        len: usize,
    },
    Owned(Vec<i8>),
}

impl WeightData {
    #[inline]
    pub(crate) fn as_slice(&self) -> &[i8] {
        match self {
            Self::Mapped { map, offset, len } => map.as_i8_slice(*offset, *len),
            Self::Owned(v) => v.as_slice(),
        }
    }
}

// Int8 matrix in row-major `[rows, cols]` order, mapped straight from disk when contiguous.
pub(crate) struct QuantWeight {
    pub rows: usize,
    pub cols: usize,
    pub data: WeightData,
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
        let map = Arc::new(ReadOnlyMapping::open(path, DOWNLOAD_BYTES)?);
        let mut r = BlobReader::new(map)?;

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

struct BlobReader {
    map: Arc<ReadOnlyMapping>,
    pos: usize,
    index: u32,
}

impl BlobReader {
    fn new(map: Arc<ReadOnlyMapping>) -> Result<Self, String> {
        let bytes = map.as_bytes();
        if bytes.len() < 64 {
            return Err("weights file too small for header".into());
        }
        let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if count != BLOB_COUNT || version != BLOB_VERSION {
            return Err(format!(
                "unexpected MILBlob header: count={count}, version={version}"
            ));
        }
        Ok(Self {
            map,
            pos: 64,
            index: 0,
        })
    }

    fn begin_blob(&mut self, expected_dtype: u32, expected_bytes: usize) -> Result<usize, String> {
        let bytes = self.map.as_bytes();
        if self.pos + 64 > bytes.len() {
            return Err(format!("truncated blob metadata at index {}", self.index));
        }
        let h = &bytes[self.pos..self.pos + 64];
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
        if end > bytes.len() {
            return Err(format!("blob {} runs past EOF", self.index));
        }
        let aligned = (end + 63) & !63;
        if aligned > bytes.len() {
            return Err(format!("blob {} padding runs past EOF", self.index));
        }
        self.pos = aligned;
        self.index += 1;
        Ok(offset)
    }

    fn read_fp16(&mut self, len: usize) -> Result<Vec<f32>, String> {
        let byte_len = len * 2;
        let offset = self.begin_blob(DTYPE_FP16, byte_len)?;
        let raw = &self.map.as_bytes()[offset..offset + byte_len];
        Ok(raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| f16_to_f32(u16::from_le_bytes(b)))
            .collect())
    }

    fn skip_zero_fp16(&mut self, len: usize) -> Result<(), String> {
        let byte_len = len * 2;
        let offset = self.begin_blob(DTYPE_FP16, byte_len)?;
        if self.map.as_bytes()[offset..offset + byte_len]
            .iter()
            .any(|&b| b != 0)
        {
            return Err(format!(
                "expected zero bias at blob {}, found non-zero bytes",
                self.index - 1
            ));
        }
        Ok(())
    }

    fn read_dequant_rows(&mut self, rows: usize, cols: usize) -> Result<Vec<f32>, String> {
        let byte_len = rows * cols;
        let offset = self.begin_blob(DTYPE_INT8, byte_len)?;
        let scale = self.read_fp16(rows)?;
        let raw = &self.map.as_bytes()[offset..offset + byte_len];
        let mut out = Vec::with_capacity(byte_len);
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
        let len = rows * cols;
        let offset = self.begin_blob(DTYPE_INT8, len)?;
        let scale = self.read_fp16(rows)?;
        let bias = if has_bias {
            Some(self.read_fp16(rows)?)
        } else {
            None
        };
        Ok(QuantWeight {
            rows,
            cols,
            data: WeightData::Mapped {
                map: Arc::clone(&self.map),
                offset,
                len,
            },
            scale,
            bias,
        })
    }

    // Permutes `[c_out, c_in, 2, 3]` into row-major `[c_out, 2, 3, c_in]` for GEMM.
    fn read_downsample_conv(&mut self, c_out: usize, c_in: usize) -> Result<QuantWeight, String> {
        debug_assert_eq!(c_out % 16, 0);
        let k = 6 * c_in;
        let offset = self.begin_blob(DTYPE_INT8, c_out * k)?;
        let raw = &self.map.as_bytes()[offset..offset + c_out * k];
        let mut permuted = vec![0i8; c_out * k];
        for row in 0..c_out {
            let src_row = &raw[row * k..(row + 1) * k];
            let dst_row = &mut permuted[row * k..(row + 1) * k];
            for kf in 0..2 {
                for kt in 0..3 {
                    for ci in 0..c_in {
                        let src = (ci * 2 + kf) * 3 + kt;
                        let col = (kf * 3 + kt) * c_in + ci;
                        dst_row[col] = src_row[src] as i8;
                    }
                }
            }
        }
        let scale = self.read_fp16(c_out)?;
        let bias = self.read_fp16(c_out)?;
        Ok(QuantWeight {
            rows: c_out,
            cols: k,
            data: WeightData::Owned(permuted),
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
        if self.index != BLOB_COUNT || self.pos != self.map.len {
            return Err(format!(
                "weights did not finish cleanly: blob {}/{BLOB_COUNT}, byte {}/{}",
                self.index, self.pos, self.map.len
            ));
        }
        Ok(())
    }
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

    #[test]
    fn mapped_blob_reader_reads_row_major_quant_and_fp16_blobs() {
        let mut buf = Vec::new();
        let mut hdr = [0u8; 64];
        hdr[0..4].copy_from_slice(&BLOB_COUNT.to_le_bytes());
        hdr[4..8].copy_from_slice(&BLOB_VERSION.to_le_bytes());
        buf.extend_from_slice(&hdr);

        let push_blob = |buf: &mut Vec<u8>, dtype: u32, payload: &[u8]| {
            let offset = buf.len() + 64;
            let mut meta = [0u8; 64];
            meta[0..4].copy_from_slice(&BLOB_SENTINEL.to_le_bytes());
            meta[4..8].copy_from_slice(&dtype.to_le_bytes());
            meta[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
            meta[16..24].copy_from_slice(&(offset as u64).to_le_bytes());
            buf.extend_from_slice(&meta);
            buf.extend_from_slice(payload);
            let pad = ((buf.len() + 63) & !63) - buf.len();
            buf.resize(buf.len() + pad, 0);
        };

        let raw: Vec<u8> = (0..(16 * 5))
            .map(|i| (i as i8).wrapping_sub(20) as u8)
            .collect();
        let expected: Vec<i8> = raw.iter().map(|&b| b as i8).collect();
        let scales: Vec<u8> = [0x3C00u16; 16]
            .iter()
            .flat_map(|b| b.to_le_bytes())
            .collect();
        push_blob(&mut buf, DTYPE_INT8, &raw);
        push_blob(&mut buf, DTYPE_FP16, &scales);
        push_blob(&mut buf, DTYPE_FP16, &[0u8; 6]);

        let path =
            crate::settings::partial(&std::env::temp_dir().join("lily-beat-mmap-test"), "bin");
        std::fs::write(&path, &buf).unwrap();
        let len = buf.len();
        {
            let map = Arc::new(ReadOnlyMapping::open(&path, len as u64).unwrap());
            let mut reader = BlobReader::new(map).unwrap();
            let q = reader.read_quant_linear(16, 5, false).unwrap();
            assert!(matches!(q.data, WeightData::Mapped { .. }));
            assert_eq!(q.data.as_slice(), expected.as_slice());
            assert_eq!(q.scale, vec![1.0; 16]);
            reader.skip_zero_fp16(3).unwrap();
            assert_eq!(reader.pos, len);
        }
        // Unmapping and closing `_file` on drop lets Windows delete the file right away.
        std::fs::remove_file(&path).unwrap();
    }
}
