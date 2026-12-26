//! Pure-Rust PLDA embedding transform, NumPy `.npy`/`.npz` loader, and
//! Variational Bayes HMM clustering (`VBx`) in `f64`.
//!
//! Implements the exact clustering math used by
//! `pyannote/speaker-diarization-community-1` (CC-BY-4.0, Hervé Bredin et al.)
//! and BUT Speech@FIT VBx (Apache-2.0, Landini et al., 2022, *"Bayesian HMM
//! clustering of x-vector sequences (VBx) in speaker diarization: theory,
//! implementation and analysis on standard tasks"*).
//!
//! # Zero-PHI & Local-Only Guarantee
//!
//! This module performs purely numerical linear algebra and Bayesian inference
//! over speaker embedding vectors and pre-downloaded `.npz` parameter archives.
//! It makes zero network calls and never logs audio or transcript content.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::Path;

use medical_core::error::AppError;
use ndarray::Array2;
use thiserror::Error;

/// Errors raised while loading PLDA `.npz`/`.npy` files or running VBx.
#[derive(Debug, Error)]
pub enum VbxError {
    /// Filesystem I/O failure reading `.npz` parameter archives.
    #[error("I/O error reading PLDA artifact: {0}")]
    Io(#[from] std::io::Error),
    /// Malformed or truncated ZIP container for `.npz`.
    #[error("Invalid .npz ZIP archive: {0}")]
    InvalidZip(String),
    /// ZIP entry uses a compression method other than `ZIP_STORED` (0).
    #[error(
        "Unsupported .npz ZIP compression method {0} (only uncompressed ZIP_STORED is supported)"
    )]
    UnsupportedCompression(u16),
    /// Malformed, unsupported, or truncated `.npy` payload.
    #[error("Invalid .npy array: {0}")]
    InvalidNpy(String),
    /// Expected named entry missing from `.npz` archive.
    #[error("Missing required .npz entry '{0}'")]
    MissingEntry(&'static str),
    /// Dimension or rank mismatch between model parameters and inputs.
    #[error("Shape mismatch: {0}")]
    ShapeMismatch(String),
    /// Invalid hyperparameter or non-finite numerical input.
    #[error("Invalid VBx/PLDA parameter: {0}")]
    InvalidParameter(String),
}

impl From<VbxError> for AppError {
    fn from(err: VbxError) -> Self {
        AppError::stt_provider(err.to_string())
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust NumPy `.npy` (v1/v2/v3) & `.npz` (ZIP_STORED) parser
// ---------------------------------------------------------------------------

const NPY_MAGIC: &[u8; 6] = b"\x93NUMPY";
const ZIP_LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_DIR_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_METHOD_STORED: u16 = 0;

/// Parsed numeric NumPy array converted into C-order (row-major) `f64`.
#[derive(Debug, Clone, PartialEq)]
pub struct NpyArray {
    /// Array dimensions (e.g. `[256]` for 1D or `[256, 128]` for 2D).
    pub shape: Vec<usize>,
    /// Row-major (C-order) elements converted to `f64`.
    pub data: Vec<f64>,
}

impl NpyArray {
    /// Convert a 1D [`NpyArray`] into a `Vec<f64>`.
    pub fn into_vec_1d(self, expected_name: &str) -> Result<Vec<f64>, VbxError> {
        if self.shape.len() != 1 {
            return Err(VbxError::ShapeMismatch(format!(
                "Expected 1D array for '{expected_name}', got shape {:?}",
                self.shape
            )));
        }
        Ok(self.data)
    }

    /// Convert a 2D [`NpyArray`] into an `ndarray::Array2<f64>`.
    pub fn into_array2(self, expected_name: &str) -> Result<Array2<f64>, VbxError> {
        if self.shape.len() != 2 {
            return Err(VbxError::ShapeMismatch(format!(
                "Expected 2D array for '{expected_name}', got shape {:?}",
                self.shape
            )));
        }
        let rows = self.shape[0];
        let cols = self.shape[1];
        Array2::from_shape_vec((rows, cols), self.data).map_err(|e| {
            VbxError::ShapeMismatch(format!(
                "Failed to build 2D array '{expected_name}' with shape ({rows}, {cols}): {e}"
            ))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NpyDtype {
    F32Le,
    F32Be,
    F64Le,
    F64Be,
}

impl NpyDtype {
    fn parse(descr: &str) -> Result<Self, VbxError> {
        let native_le = cfg!(target_endian = "little");
        match descr {
            "<f4" => Ok(Self::F32Le),
            ">f4" => Ok(Self::F32Be),
            "=f4" | "f4" => Ok(if native_le { Self::F32Le } else { Self::F32Be }),
            "<f8" => Ok(Self::F64Le),
            ">f8" => Ok(Self::F64Be),
            "=f8" | "f8" => Ok(if native_le { Self::F64Le } else { Self::F64Be }),
            other => Err(VbxError::InvalidNpy(format!(
                "Unsupported .npy dtype '{other}' (expected float32 or float64)"
            ))),
        }
    }

    fn elem_size(self) -> usize {
        match self {
            Self::F32Le | Self::F32Be => 4,
            Self::F64Le | Self::F64Be => 8,
        }
    }

    fn read_elem(self, bytes: &[u8]) -> f64 {
        match self {
            Self::F32Le => f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64,
            Self::F32Be => f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64,
            Self::F64Le => f64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]),
            Self::F64Be => f64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]),
        }
    }
}

/// Extract the value substring for a key inside a NumPy Python dict literal.
fn extract_npy_dict_value<'a>(dict_inner: &'a str, key: &str) -> Result<&'a str, VbxError> {
    let single_key = format!("'{key}'");
    let double_key = format!("\"{key}\"");
    let key_pos = dict_inner
        .find(&single_key)
        .or_else(|| dict_inner.find(&double_key))
        .ok_or_else(|| VbxError::InvalidNpy(format!("Missing '{key}' in .npy header")))?;

    let after_key = &dict_inner[key_pos + key.len() + 2..];
    let colon_pos = after_key
        .find(':')
        .ok_or_else(|| VbxError::InvalidNpy(format!("Missing ':' after '{key}' in .npy header")))?;
    let rest = after_key[colon_pos + 1..].trim_start();

    if let Some(stripped) = rest.strip_prefix('\'') {
        let end = stripped.find('\'').ok_or_else(|| {
            VbxError::InvalidNpy(format!("Unterminated string value for '{key}'"))
        })?;
        return Ok(&stripped[..end]);
    }
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"').ok_or_else(|| {
            VbxError::InvalidNpy(format!("Unterminated string value for '{key}'"))
        })?;
        return Ok(&stripped[..end]);
    }
    if rest.starts_with('(') {
        let end = rest
            .find(')')
            .ok_or_else(|| VbxError::InvalidNpy(format!("Unterminated tuple value for '{key}'")))?;
        return Ok(&rest[..=end]);
    }
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Ok(rest[..end].trim())
}

fn parse_npy_shape(tuple_str: &str) -> Result<Vec<usize>, VbxError> {
    let inner = tuple_str
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| VbxError::InvalidNpy(format!("Invalid shape tuple '{tuple_str}'")))?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut dims = Vec::new();
    for part in inner.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let dim = trimmed.parse::<usize>().map_err(|e| {
            VbxError::InvalidNpy(format!("Invalid dimension '{trimmed}' in shape: {e}"))
        })?;
        dims.push(dim);
    }
    Ok(dims)
}

/// Convert an N-D Fortran-order (column-major) flat buffer into C-order (row-major).
fn fortran_to_c_order(data: &[f64], shape: &[usize]) -> Vec<f64> {
    if shape.len() <= 1 || data.is_empty() {
        return data.to_vec();
    }
    if shape.len() == 2 {
        let rows = shape[0];
        let cols = shape[1];
        let mut out = vec![0.0; data.len()];
        for c in 0..cols {
            for r in 0..rows {
                out[r * cols + c] = data[c * rows + r];
            }
        }
        return out;
    }

    // General N-D conversion via Fortran strides -> C index.
    let ndim = shape.len();
    let mut c_strides = vec![1usize; ndim];
    for d in (0..ndim - 1).rev() {
        c_strides[d] = c_strides[d + 1] * shape[d + 1];
    }
    let mut out = vec![0.0; data.len()];
    let mut coords = vec![0usize; ndim];
    for &val in data {
        let c_idx: usize = coords
            .iter()
            .zip(c_strides.iter())
            .map(|(&idx, &stride)| idx * stride)
            .sum();
        out[c_idx] = val;
        // Increment in Fortran order (axis 0 fastest).
        for d in 0..ndim {
            coords[d] += 1;
            if coords[d] < shape[d] {
                break;
            }
            coords[d] = 0;
        }
    }
    out
}

/// Parse a NumPy `.npy` binary buffer (format v1.0, v2.0, or v3.0) containing
/// `float32` or `float64` values in C-order or Fortran-order.
pub fn parse_npy(bytes: &[u8]) -> Result<NpyArray, VbxError> {
    if bytes.len() < 10 || &bytes[..6] != NPY_MAGIC {
        return Err(VbxError::InvalidNpy(
            "Missing \\x93NUMPY magic header".to_string(),
        ));
    }
    let major = bytes[6];
    let minor = bytes[7];
    let (header_len, header_start) = match major {
        1 => {
            let len = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
            (len, 10usize)
        }
        2 | 3 => {
            if bytes.len() < 12 {
                return Err(VbxError::InvalidNpy(
                    "Truncated v2/v3 .npy header length".to_string(),
                ));
            }
            let len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
            (len, 12usize)
        }
        _ => {
            return Err(VbxError::InvalidNpy(format!(
                "Unsupported .npy format version {major}.{minor}"
            )));
        }
    };

    let data_start = header_start
        .checked_add(header_len)
        .ok_or_else(|| VbxError::InvalidNpy("Header length overflow".to_string()))?;
    if data_start > bytes.len() {
        return Err(VbxError::InvalidNpy(format!(
            "Truncated .npy header: need {data_start} bytes, got {}",
            bytes.len()
        )));
    }

    let header_str = std::str::from_utf8(&bytes[header_start..data_start])
        .map_err(|e| VbxError::InvalidNpy(format!("Non-UTF-8 .npy header: {e}")))?
        .trim();
    let dict_inner = header_str
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .ok_or_else(|| VbxError::InvalidNpy("Malformed .npy header dict".to_string()))?;

    let descr = extract_npy_dict_value(dict_inner, "descr")?;
    let dtype = NpyDtype::parse(descr)?;

    let fortran_str = extract_npy_dict_value(dict_inner, "fortran_order")?;
    let fortran_order = match fortran_str {
        "True" => true,
        "False" => false,
        other => {
            return Err(VbxError::InvalidNpy(format!(
                "Invalid fortran_order value '{other}'"
            )));
        }
    };

    let shape_str = extract_npy_dict_value(dict_inner, "shape")?;
    let shape = parse_npy_shape(shape_str)?;
    let numel = shape.iter().try_fold(1usize, |acc, &d| acc.checked_mul(d));
    let numel =
        numel.ok_or_else(|| VbxError::InvalidNpy("Element count overflow in shape".to_string()))?;

    let elem_size = dtype.elem_size();
    let expected_data_bytes = numel
        .checked_mul(elem_size)
        .ok_or_else(|| VbxError::InvalidNpy("Payload byte size overflow".to_string()))?;
    let payload = &bytes[data_start..];
    if payload.len() < expected_data_bytes {
        return Err(VbxError::InvalidNpy(format!(
            "Truncated .npy payload: expected {expected_data_bytes} bytes, got {}",
            payload.len()
        )));
    }

    let mut raw_values = Vec::with_capacity(numel);
    for chunk in payload[..expected_data_bytes].chunks_exact(elem_size) {
        raw_values.push(dtype.read_elem(chunk));
    }

    let data = if fortran_order {
        fortran_to_c_order(&raw_values, &shape)
    } else {
        raw_values
    };

    Ok(NpyArray { shape, data })
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16, VbxError> {
    let slice = bytes
        .get(off..off + 2)
        .ok_or_else(|| VbxError::InvalidZip("Unexpected EOF reading u16".to_string()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32, VbxError> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or_else(|| VbxError::InvalidZip("Unexpected EOF reading u32".to_string()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Locate the ZIP End-Of-Central-Directory (EOCD) record scanning backwards
/// from the end of `bytes` (up to the 64 KiB comment ceiling).
fn find_zip_eocd(bytes: &[u8]) -> Result<usize, VbxError> {
    const MIN_EOCD_LEN: usize = 22;
    if bytes.len() < MIN_EOCD_LEN {
        return Err(VbxError::InvalidZip(
            "File too small to be a ZIP/.npz archive".to_string(),
        ));
    }
    let min_pos = bytes.len().saturating_sub(MIN_EOCD_LEN + 65_535);
    let max_pos = bytes.len() - MIN_EOCD_LEN;
    for pos in (min_pos..=max_pos).rev() {
        if read_u32_le(bytes, pos)? == ZIP_EOCD_SIG {
            let comment_len = read_u16_le(bytes, pos + 20)? as usize;
            if pos + MIN_EOCD_LEN + comment_len == bytes.len() {
                return Ok(pos);
            }
        }
    }
    Err(VbxError::InvalidZip(
        "Could not locate ZIP End-Of-Central-Directory record".to_string(),
    ))
}

/// Parse an uncompressed NumPy `.npz` archive (ZIP_STORED, the default output
/// of `numpy.savez` used by `pyannote/speaker-diarization-community-1`'s
/// `plda.npz` and `xvec_transform.npz`).
///
/// Entry names have their trailing `.npy` extension stripped (so `mu.npy` is
/// indexed under `"mu"`).
pub fn parse_npz(bytes: &[u8]) -> Result<HashMap<String, NpyArray>, VbxError> {
    let eocd_off = find_zip_eocd(bytes)?;
    let entry_count = read_u16_le(bytes, eocd_off + 10)? as usize;
    let cd_size = read_u32_le(bytes, eocd_off + 12)? as usize;
    let cd_offset = read_u32_le(bytes, eocd_off + 16)? as usize;

    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| VbxError::InvalidZip("Central directory range overflow".to_string()))?;
    if cd_end > eocd_off {
        return Err(VbxError::InvalidZip(
            "Central directory extends past EOCD record".to_string(),
        ));
    }

    let mut arrays = HashMap::with_capacity(entry_count);
    let mut cursor = cd_offset;

    for _ in 0..entry_count {
        if cursor + 46 > cd_end {
            return Err(VbxError::InvalidZip(
                "Truncated ZIP central directory header".to_string(),
            ));
        }
        if read_u32_le(bytes, cursor)? != ZIP_CENTRAL_DIR_SIG {
            return Err(VbxError::InvalidZip(
                "Invalid ZIP central directory entry signature".to_string(),
            ));
        }
        let method = read_u16_le(bytes, cursor + 10)?;
        let comp_size = read_u32_le(bytes, cursor + 20)? as usize;
        let uncomp_size = read_u32_le(bytes, cursor + 24)? as usize;
        let name_len = read_u16_le(bytes, cursor + 28)? as usize;
        let extra_len = read_u16_le(bytes, cursor + 30)? as usize;
        let comment_len = read_u16_le(bytes, cursor + 32)? as usize;
        let local_header_off = read_u32_le(bytes, cursor + 42)? as usize;

        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| VbxError::InvalidZip("Central directory entry overflow".to_string()))?;
        if next_cursor > cd_end {
            return Err(VbxError::InvalidZip(
                "Central directory entry exceeds directory bounds".to_string(),
            ));
        }

        let raw_name = std::str::from_utf8(&bytes[name_start..name_end])
            .map_err(|e| VbxError::InvalidZip(format!("Non-UTF-8 ZIP entry name: {e}")))?;
        if raw_name.contains("..") || raw_name.starts_with('/') || raw_name.starts_with('\\') {
            return Err(VbxError::InvalidZip(format!(
                "Unsafe ZIP entry path '{raw_name}'"
            )));
        }

        if method != ZIP_METHOD_STORED {
            return Err(VbxError::UnsupportedCompression(method));
        }
        if comp_size != uncomp_size {
            return Err(VbxError::InvalidZip(format!(
                "Stored ZIP entry '{raw_name}' has mismatched sizes ({comp_size} vs {uncomp_size})"
            )));
        }

        if local_header_off + 30 > bytes.len() {
            return Err(VbxError::InvalidZip(
                "Local file header offset out of bounds".to_string(),
            ));
        }
        if read_u32_le(bytes, local_header_off)? != ZIP_LOCAL_FILE_HEADER_SIG {
            return Err(VbxError::InvalidZip(
                "Invalid ZIP local file header signature".to_string(),
            ));
        }
        let local_name_len = read_u16_le(bytes, local_header_off + 26)? as usize;
        let local_extra_len = read_u16_le(bytes, local_header_off + 28)? as usize;
        let payload_start = local_header_off
            .checked_add(30)
            .and_then(|v| v.checked_add(local_name_len))
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or_else(|| VbxError::InvalidZip("Local payload offset overflow".to_string()))?;
        let payload_end = payload_start
            .checked_add(uncomp_size)
            .ok_or_else(|| VbxError::InvalidZip("Local payload end overflow".to_string()))?;
        if payload_end > bytes.len() {
            return Err(VbxError::InvalidZip(format!(
                "ZIP entry '{raw_name}' payload truncated"
            )));
        }

        let key = raw_name
            .strip_suffix(".npy")
            .unwrap_or(raw_name)
            .to_string();
        let arr = parse_npy(&bytes[payload_start..payload_end])?;
        arrays.insert(key, arr);

        cursor = next_cursor;
    }

    Ok(arrays)
}

// ---------------------------------------------------------------------------
// PLDA Model & Embedding Transform
// ---------------------------------------------------------------------------

/// Loaded PLDA preprocessing (`xvec_transform.npz`) and diagonalized PLDA
/// parameters (`plda.npz`) for `pyannote/speaker-diarization-community-1`.
///
/// The transform maps raw speaker embeddings `x` (typically 256-dim WeSpeaker
/// ResNet34-LM vectors) into the diagonalized PLDA latent space (128-dim) where
/// within-speaker covariance is `I` and between-speaker covariance is `diag(psi)`.
#[derive(Debug, Clone)]
pub struct PldaModel {
    /// Raw embedding centering mean (`D_in`, e.g. 256).
    mean1: Vec<f64>,
    /// LDA projection matrix (`D_in x D_lda`, e.g. `256 x 128`).
    lda: Array2<f64>,
    /// Post-LDA centering mean (`D_lda`, e.g. 128).
    mean2: Vec<f64>,
    /// PLDA mean vector (`D_lda`, e.g. 128).
    mu: Vec<f64>,
    /// PLDA diagonalizing projection (`D_lda x D_lda`), rows sorted descending by `psi`.
    tr: Array2<f64>,
    /// Diagonalized between-speaker covariance eigenvalues (`D_lda`), positive & sorted descending.
    psi: Vec<f64>,
}

impl PldaModel {
    /// Load `xvec_transform.npz` and `plda.npz` from disk.
    pub fn from_npz_files(xvec_transform_path: &Path, plda_path: &Path) -> Result<Self, VbxError> {
        let xvec_bytes = std::fs::read(xvec_transform_path)?;
        let plda_bytes = std::fs::read(plda_path)?;
        Self::from_npz_bytes(&xvec_bytes, &plda_bytes)
    }

    /// Parse `xvec_transform.npz` (`mean1`, `mean2`, `lda`) and `plda.npz`
    /// (`mu`, `tr`, `psi`) from in-memory byte slices.
    pub fn from_npz_bytes(
        xvec_transform_bytes: &[u8],
        plda_bytes: &[u8],
    ) -> Result<Self, VbxError> {
        let mut xvec = parse_npz(xvec_transform_bytes)?;
        let mut plda = parse_npz(plda_bytes)?;

        let mean1 = xvec
            .remove("mean1")
            .ok_or(VbxError::MissingEntry("mean1"))?
            .into_vec_1d("mean1")?;
        let mean2 = xvec
            .remove("mean2")
            .ok_or(VbxError::MissingEntry("mean2"))?
            .into_vec_1d("mean2")?;
        let lda = xvec
            .remove("lda")
            .ok_or(VbxError::MissingEntry("lda"))?
            .into_array2("lda")?;

        let mu = plda
            .remove("mu")
            .ok_or(VbxError::MissingEntry("mu"))?
            .into_vec_1d("mu")?;
        let tr = plda
            .remove("tr")
            .ok_or(VbxError::MissingEntry("tr"))?
            .into_array2("tr")?;
        let psi = plda
            .remove("psi")
            .ok_or(VbxError::MissingEntry("psi"))?
            .into_vec_1d("psi")?;

        Self::from_parts(mean1, lda, mean2, mu, tr, psi)
    }

    /// Construct a validated [`PldaModel`] from raw matrices and vectors.
    ///
    /// Automatically sorts `(psi[i], tr[i, :])` in descending order of `psi`
    /// (algebraically equivalent to `eigh(B, W)` followed by `[::-1]` since
    /// `W = (tr^T tr)^{-1}` and `B = (tr^T diag(psi)^{-1} tr)^{-1}` satisfy
    /// `tr W tr^T = I` and `tr B tr^T = diag(psi)`).
    pub fn from_parts(
        mean1: Vec<f64>,
        lda: Array2<f64>,
        mean2: Vec<f64>,
        mu: Vec<f64>,
        tr: Array2<f64>,
        psi: Vec<f64>,
    ) -> Result<Self, VbxError> {
        let d_in = mean1.len();
        let d_lda = mean2.len();
        if d_in == 0 || d_lda == 0 {
            return Err(VbxError::ShapeMismatch(
                "PLDA dimensions must be non-zero".to_string(),
            ));
        }
        if lda.dim() != (d_in, d_lda) {
            return Err(VbxError::ShapeMismatch(format!(
                "lda shape {:?} does not match (mean1={d_in}, mean2={d_lda})",
                lda.dim()
            )));
        }
        if mu.len() != d_lda {
            return Err(VbxError::ShapeMismatch(format!(
                "plda mu length {} does not match lda_dim {d_lda}",
                mu.len()
            )));
        }
        if tr.dim() != (d_lda, d_lda) {
            return Err(VbxError::ShapeMismatch(format!(
                "plda tr shape {:?} does not match ({d_lda}, {d_lda})",
                tr.dim()
            )));
        }
        if psi.len() != d_lda {
            return Err(VbxError::ShapeMismatch(format!(
                "plda psi length {} does not match lda_dim {d_lda}",
                psi.len()
            )));
        }

        let all_finite = mean1.iter().all(|v| v.is_finite())
            && lda.iter().all(|v| v.is_finite())
            && mean2.iter().all(|v| v.is_finite())
            && mu.iter().all(|v| v.is_finite())
            && tr.iter().all(|v| v.is_finite())
            && psi.iter().all(|v| v.is_finite());
        if !all_finite {
            return Err(VbxError::InvalidParameter(
                "PLDA parameters contain non-finite values".to_string(),
            ));
        }
        if psi.iter().any(|&v| v < 0.0) {
            return Err(VbxError::InvalidParameter(
                "PLDA psi eigenvalues must be non-negative".to_string(),
            ));
        }

        // Reorder rows of `tr` and entries of `psi` in descending order of `psi`
        // (stable deterministic tie-break by original index).
        let mut order: Vec<usize> = (0..d_lda).collect();
        order.sort_by(|&a, &b| psi[b].total_cmp(&psi[a]).then_with(|| a.cmp(&b)));

        let sorted_psi: Vec<f64> = order.iter().map(|&i| psi[i]).collect();
        let mut sorted_tr = Array2::<f64>::zeros((d_lda, d_lda));
        for (new_row, &old_row) in order.iter().enumerate() {
            for c in 0..d_lda {
                sorted_tr[[new_row, c]] = tr[[old_row, c]];
            }
        }

        Ok(Self {
            mean1,
            lda,
            mean2,
            mu,
            tr: sorted_tr,
            psi: sorted_psi,
        })
    }

    /// Expected input embedding dimensionality (e.g. 256 for WeSpeaker ResNet34-LM).
    pub fn input_dim(&self) -> usize {
        self.mean1.len()
    }

    /// PLDA latent dimensionality (e.g. 128 for `community-1`).
    pub fn plda_dim(&self) -> usize {
        self.psi.len()
    }

    /// Diagonalized between-speaker covariance eigenvalues `psi` (`Phi` in VBx),
    /// sorted descending.
    pub fn psi(&self) -> &[f64] {
        &self.psi
    }

    /// Stage 1 of PLDA preprocessing (`xvec_tf`):
    /// `mean1` centering -> `sqrt(D_in) * L2_norm` -> `LDA` projection ->
    /// `mean2` centering -> `sqrt(D_lda) * L2_norm`.
    pub fn transform_xvec(&self, embeddings: &[Vec<f64>]) -> Result<Array2<f64>, VbxError> {
        let n = embeddings.len();
        let d_in = self.input_dim();
        let d_lda = self.plda_dim();
        if n == 0 {
            return Ok(Array2::zeros((0, d_lda)));
        }

        let scale_in = (d_in as f64).sqrt();
        let scale_lda = (d_lda as f64).sqrt();
        let mut out = Array2::<f64>::zeros((n, d_lda));
        let mut centered = vec![0.0_f64; d_in];
        let mut projected = vec![0.0_f64; d_lda];

        for (row_idx, emb) in embeddings.iter().enumerate() {
            if emb.len() != d_in {
                return Err(VbxError::ShapeMismatch(format!(
                    "Embedding {row_idx} has dim {}, expected {d_in}",
                    emb.len()
                )));
            }
            if emb.iter().any(|v| !v.is_finite()) {
                return Err(VbxError::InvalidParameter(format!(
                    "Embedding {row_idx} contains non-finite values"
                )));
            }

            // 1. Center by mean1 and L2-normalize scaled by sqrt(D_in).
            let mut sq_norm = 0.0_f64;
            for i in 0..d_in {
                let c = emb[i] - self.mean1[i];
                centered[i] = c;
                sq_norm += c * c;
            }
            let norm1 = sq_norm.sqrt();
            if norm1 > 0.0 {
                let factor = scale_in / norm1;
                for c in &mut centered {
                    *c *= factor;
                }
            } else {
                centered.fill(0.0);
            }

            // 2. LDA projection: y = centered @ lda.
            projected.fill(0.0);
            for i in 0..d_in {
                let xi = centered[i];
                if xi == 0.0 {
                    continue;
                }
                for j in 0..d_lda {
                    projected[j] += xi * self.lda[[i, j]];
                }
            }

            // 3. Center by mean2 and L2-normalize scaled by sqrt(D_lda).
            let mut sq_norm2 = 0.0_f64;
            for j in 0..d_lda {
                let c = projected[j] - self.mean2[j];
                projected[j] = c;
                sq_norm2 += c * c;
            }
            let norm2 = sq_norm2.sqrt();
            if norm2 > 0.0 {
                let factor = scale_lda / norm2;
                for j in 0..d_lda {
                    out[[row_idx, j]] = projected[j] * factor;
                }
            }
        }

        Ok(out)
    }

    /// Stage 2 of PLDA preprocessing (`plda_tf`):
    /// `fea = (xvec - mu) @ tr[..dim, :]^T`.
    pub fn transform_plda(
        &self,
        xvec: &Array2<f64>,
        lda_dim: Option<usize>,
    ) -> Result<Array2<f64>, VbxError> {
        let (n, d) = xvec.dim();
        let d_lda = self.plda_dim();
        if d != d_lda {
            return Err(VbxError::ShapeMismatch(format!(
                "xvec width {d} does not match PLDA dim {d_lda}"
            )));
        }
        let out_dim = lda_dim.unwrap_or(d_lda).min(d_lda);
        if out_dim == 0 {
            return Err(VbxError::InvalidParameter(
                "lda_dim must be >= 1".to_string(),
            ));
        }

        let mut out = Array2::<f64>::zeros((n, out_dim));
        let mut centered = vec![0.0_f64; d_lda];
        for r in 0..n {
            for j in 0..d_lda {
                centered[j] = xvec[[r, j]] - self.mu[j];
            }
            for k in 0..out_dim {
                let mut acc = 0.0_f64;
                for j in 0..d_lda {
                    acc += centered[j] * self.tr[[k, j]];
                }
                out[[r, k]] = acc;
            }
        }
        Ok(out)
    }

    /// Full PLDA transform (`xvec_tf` followed by `plda_tf`) from raw `f64` embeddings.
    pub fn transform(&self, embeddings: &[Vec<f64>]) -> Result<Array2<f64>, VbxError> {
        let xvec = self.transform_xvec(embeddings)?;
        self.transform_plda(&xvec, None)
    }

    /// Convenience wrapper accepting raw `f32` speaker embeddings (e.g. directly
    /// from ONNX WeSpeaker ResNet34-LM).
    pub fn transform_f32(&self, embeddings: &[Vec<f32>]) -> Result<Array2<f64>, VbxError> {
        let as_f64: Vec<Vec<f64>> = embeddings
            .iter()
            .map(|e| e.iter().map(|&v| v as f64).collect())
            .collect();
        self.transform(&as_f64)
    }
}

// ---------------------------------------------------------------------------
// AHC Initialization (Centroid Linkage on L2-Normalized Embeddings)
// ---------------------------------------------------------------------------

/// Run deterministic Agglomerative Hierarchical Clustering (centroid linkage,
/// Euclidean distance on L2-normalized embeddings) matching `pyannote.audio`'s
/// `VBxClustering` initialization (`threshold = 0.6` by default).
///
/// Returns zero-based contiguous cluster IDs of length `embeddings.len()`.
pub fn ahc_cluster(embeddings: &[Vec<f64>], threshold: f64) -> Result<Vec<usize>, VbxError> {
    if !threshold.is_finite() || threshold < 0.0 {
        return Err(VbxError::InvalidParameter(format!(
            "AHC threshold must be finite and >= 0.0, got {threshold}"
        )));
    }
    let n = embeddings.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let dim = embeddings[0].len();
    if dim == 0 {
        return Err(VbxError::ShapeMismatch(
            "Cannot run AHC on 0-dimensional embeddings".to_string(),
        ));
    }
    if n == 1 {
        return Ok(vec![0]);
    }

    // L2-normalize each embedding (zero-norm vectors stay zero).
    let mut centroids: Vec<Vec<f64>> = Vec::with_capacity(n);
    for (idx, emb) in embeddings.iter().enumerate() {
        if emb.len() != dim {
            return Err(VbxError::ShapeMismatch(format!(
                "AHC embedding {idx} dim {} != expected {dim}",
                emb.len()
            )));
        }
        if emb.iter().any(|v| !v.is_finite()) {
            return Err(VbxError::InvalidParameter(format!(
                "AHC embedding {idx} contains non-finite values"
            )));
        }
        let norm = emb.iter().map(|&v| v * v).sum::<f64>().sqrt();
        let normed = if norm > 0.0 {
            emb.iter().map(|&v| v / norm).collect()
        } else {
            vec![0.0; dim]
        };
        centroids.push(normed);
    }

    // Compact upper-triangular squared Euclidean distance matrix for O(N^2 * D)
    // initialization + O(k) Lance-Williams centroid updates per merge.
    let mut row_off = vec![0usize; n];
    let mut total_pairs = 0usize;
    for (i, off) in row_off.iter_mut().enumerate() {
        *off = total_pairs;
        total_pairs += n - 1 - i;
    }
    let mut dist_sq = vec![0.0_f64; total_pairs];
    let mut nn_idx = vec![0usize; n];
    let mut nn_dist = vec![f64::INFINITY; n];

    for i in 0..n {
        let ci = &centroids[i];
        let base = row_off[i];
        for j in (i + 1)..n {
            let cj = &centroids[j];
            let mut d = 0.0_f64;
            for k in 0..dim {
                let diff = ci[k] - cj[k];
                d += diff * diff;
            }
            dist_sq[base + (j - i - 1)] = d;
            if d < nn_dist[i] || (d == nn_dist[i] && j < nn_idx[i]) {
                nn_dist[i] = d;
                nn_idx[i] = j;
            }
            if d < nn_dist[j] || (d == nn_dist[j] && i < nn_idx[j]) {
                nn_dist[j] = d;
                nn_idx[j] = i;
            }
        }
    }
    // `centroids` is no longer needed once pairwise squared distances are cached;
    // Lance-Williams UPGMC updates squared distances exactly in O(1) per pair.
    drop(centroids);

    #[inline]
    fn pair_idx(row_off: &[usize], a: usize, b: usize) -> usize {
        if a < b {
            row_off[a] + (b - a - 1)
        } else {
            row_off[b] + (a - b - 1)
        }
    }

    let mut members: Vec<Vec<usize>> = (0..n).map(|idx| vec![idx]).collect();
    let mut active_ids: Vec<usize> = (0..n).collect();

    let thresh_sq = threshold * threshold;
    while active_ids.len() > 1 {
        // Find global minimum distance pair (i < j), breaking ties lexicographically
        // by earliest member index (exact match with sequential scan order).
        let mut best_dist_sq = f64::INFINITY;
        let mut best_i = 0usize;
        let mut best_j = 0usize;
        for &u in &active_ids {
            let d = nn_dist[u];
            if d > best_dist_sq {
                continue;
            }
            let v = nn_idx[u];
            let (a, b) = if u < v { (u, v) } else { (v, u) };
            if d < best_dist_sq || (d == best_dist_sq && (a, b) < (best_i, best_j)) {
                best_dist_sq = d;
                best_i = a;
                best_j = b;
            }
        }

        if best_dist_sq > thresh_sq {
            break;
        }

        let i = best_i;
        let j = best_j;

        // Merge cluster j into cluster i (i < j keeps slot i equal to its
        // smallest member index).
        let wi = members[i].len() as f64;
        let wj = members[j].len() as f64;
        let w_total = wi + wj;
        let alpha = wi / w_total;
        let beta = wj / w_total;
        let gamma_lw = alpha * beta * best_dist_sq;

        let members_j = std::mem::take(&mut members[j]);
        members[i].extend(members_j);

        // Remove j from active_ids while preserving sorted ascending order.
        if let Ok(pos) = active_ids.binary_search(&j) {
            active_ids.remove(pos);
        }

        // Update distances d^2(i_new, m) via exact UPGMC Lance-Williams formula:
        //   d^2(i U j, m) = alpha * d^2(i, m) + beta * d^2(j, m) - alpha * beta * d^2(i, j)
        // and maintain nearest-neighbor cache in O(k).
        nn_dist[i] = f64::INFINITY;
        nn_idx[i] = 0;

        let mut need_recompute: Vec<usize> = Vec::new();
        for &m in &active_ids {
            if m == i {
                continue;
            }
            let d_im = dist_sq[pair_idx(&row_off, i, m)];
            let d_jm = dist_sq[pair_idx(&row_off, j, m)];
            let d_new = (alpha * d_im + beta * d_jm - gamma_lw).max(0.0);
            dist_sq[pair_idx(&row_off, i, m)] = d_new;

            if d_new < nn_dist[i] || (d_new == nn_dist[i] && m < nn_idx[i]) {
                nn_dist[i] = d_new;
                nn_idx[i] = m;
            }

            if nn_idx[m] == i || nn_idx[m] == j {
                // Centroid linkage can increase distance after a merge, so
                // clusters whose nearest neighbor was i or j must rescan.
                need_recompute.push(m);
            } else if d_new < nn_dist[m] || (d_new == nn_dist[m] && i < nn_idx[m]) {
                nn_dist[m] = d_new;
                nn_idx[m] = i;
            }
        }

        for m in need_recompute {
            let mut best_d = f64::INFINITY;
            let mut best_v = 0usize;
            for &v in &active_ids {
                if v == m {
                    continue;
                }
                let d = dist_sq[pair_idx(&row_off, m, v)];
                if d < best_d || (d == best_d && v < best_v) {
                    best_d = d;
                    best_v = v;
                }
            }
            nn_dist[m] = best_d;
            nn_idx[m] = best_v;
        }
    }

    // `active_ids` is already sorted ascending by earliest member index because
    // each merge folds the larger slot `j` into the smaller slot `i`.
    let mut labels = vec![0usize; n];
    for (cluster_id, &slot) in active_ids.iter().enumerate() {
        for &m in &members[slot] {
            labels[m] = cluster_id;
        }
    }
    Ok(labels)
}

/// Convert hard AHC cluster labels into a soft initial responsibility matrix
/// `gamma` (`T x K`) via row-wise `softmax(one_hot * init_smoothing)`.
///
/// Matches `pyannote/audio/utils/vbx.py::cluster_vbx` (`init_smoothing = 7.0`).
/// When `init_smoothing < 0.0`, produces exact one-hot rows.
pub fn ahc_labels_to_soft_posteriors(labels: &[usize], init_smoothing: f64) -> Array2<f64> {
    let t = labels.len();
    if t == 0 {
        return Array2::zeros((0, 0));
    }
    let k = labels.iter().copied().max().unwrap_or(0) + 1;
    let mut gamma = Array2::<f64>::zeros((t, k));

    if init_smoothing < 0.0 || k == 1 {
        for (row, &lbl) in labels.iter().enumerate() {
            gamma[[row, lbl]] = 1.0;
        }
        return gamma;
    }

    // Softmax of `[0, ..., init_smoothing, ..., 0]` is closed-form:
    // exp(s) / (exp(s) + (K - 1)) on the assigned class and 1 / (exp(s) + K - 1) elsewhere.
    let exp_s = init_smoothing.exp();
    let denom = exp_s + (k - 1) as f64;
    let p_on = exp_s / denom;
    let p_off = 1.0 / denom;
    for (row, &lbl) in labels.iter().enumerate() {
        for col in 0..k {
            gamma[[row, col]] = if col == lbl { p_on } else { p_off };
        }
    }
    gamma
}

// ---------------------------------------------------------------------------
// Variational Bayes HMM Clustering (`vbx_cluster`)
// ---------------------------------------------------------------------------

/// Hyperparameters for [`vbx_cluster`].
///
/// Defaults match `pyannote/speaker-diarization-community-1` (`config.yaml`):
/// `fa = 0.07`, `fb = 0.8`, `loop_p = 0.0`, `max_iters = 20`.
#[derive(Debug, Clone)]
pub struct VbxConfig {
    /// Acoustic scale factor `Fa` (scales sufficient statistics / likelihoods).
    pub fa: f64,
    /// Speaker regularization `Fb` (larger values penalize extra speakers more strongly).
    pub fb: f64,
    /// HMM self-transition probability (`0.0` = i.i.d. GMM update as in
    /// `pyannote/community-1`; `(0.0, 1.0)` = full Baum-Welch forward-backward HMM).
    pub loop_p: f64,
    /// Maximum number of Variational Bayes EM iterations.
    pub max_iters: usize,
    /// ELBO convergence tolerance; stops early when `ELBO[i] - ELBO[i-1] < epsilon`.
    pub epsilon: f64,
    /// Optional minimum number of speakers to enforce after VBx convergence.
    pub min_speakers: Option<usize>,
    /// Optional maximum number of speakers to enforce after VBx convergence.
    pub max_speakers: Option<usize>,
    /// Speaker weight threshold below which redundant speakers are pruned (`1e-7` in pyannote).
    pub speaker_prune_threshold: f64,
}

impl Default for VbxConfig {
    fn default() -> Self {
        Self {
            fa: 0.07,
            fb: 0.8,
            loop_p: 0.0,
            max_iters: 20,
            epsilon: 1e-4,
            min_speakers: None,
            max_speakers: None,
            speaker_prune_threshold: 1e-7,
        }
    }
}

/// Output of [`vbx_cluster`].
#[derive(Debug, Clone)]
pub struct VbxResult {
    /// Converged per-embedding speaker responsibilities (`T x S`), rows sum to 1.
    pub gamma: Array2<f64>,
    /// Converged speaker weights (`S`), summing to 1. Redundant speakers collapse near 0.
    pub pi: Vec<f64>,
    /// Hard zero-based contiguous speaker cluster assignment per input embedding (`T`).
    pub assignments: Vec<usize>,
    /// Number of surviving speakers in `assignments`.
    pub num_speakers: usize,
    /// `true` iff `min_speakers` or `max_speakers` explicitly overrode VBx's
    /// automatic speaker count via deterministic K-Means fallback.
    pub constrained_override: bool,
    /// Variational lower bound (ELBO) recorded at each VB iteration.
    pub elbo_history: Vec<f64>,
}

/// Numerically stable `log(sum_i exp(xs[i]))`.
fn logsumexp_slice(xs: &[f64]) -> f64 {
    let max = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !max.is_finite() {
        return max;
    }
    let sum_exp: f64 = xs.iter().map(|&v| (v - max).exp()).sum();
    max + sum_exp.ln()
}

/// Log-space Forward-Backward algorithm for the VBx HMM with transition matrix
/// `tr[i, j] = loop_p * I[i==j] + (1 - loop_p) * pi[j]`.
///
/// Returns `(gamma, log_px, log_a, log_b)`.
fn forward_backward_hmm(
    log_p: &Array2<f64>,
    pi: &[f64],
    loop_p: f64,
) -> (Array2<f64>, f64, Array2<f64>, Array2<f64>) {
    let (t_len, s_len) = log_p.dim();
    let eps = 1e-300_f64;

    let log_pi: Vec<f64> = pi.iter().map(|&p| (p.max(0.0) + eps).ln()).collect();
    let mut log_tr = Array2::<f64>::zeros((s_len, s_len));
    for i in 0..s_len {
        for j in 0..s_len {
            let p_ij = (if i == j { loop_p } else { 0.0 }) + (1.0 - loop_p) * pi[j].max(0.0);
            log_tr[[i, j]] = (p_ij + eps).ln();
        }
    }

    // Forward pass: logA[t, j]
    let mut log_a = Array2::<f64>::zeros((t_len, s_len));
    for s in 0..s_len {
        log_a[[0, s]] = log_p[[0, s]] + log_pi[s];
    }
    let mut buf = vec![0.0_f64; s_len];
    for t in 1..t_len {
        for j in 0..s_len {
            for i in 0..s_len {
                buf[i] = log_a[[t - 1, i]] + log_tr[[i, j]];
            }
            log_a[[t, j]] = log_p[[t, j]] + logsumexp_slice(&buf);
        }
    }

    // Backward pass: logB[t, i]
    let mut log_b = Array2::<f64>::zeros((t_len, s_len));
    for t in (0..t_len.saturating_sub(1)).rev() {
        for i in 0..s_len {
            for j in 0..s_len {
                buf[j] = log_tr[[i, j]] + log_p[[t + 1, j]] + log_b[[t + 1, j]];
            }
            log_b[[t, i]] = logsumexp_slice(&buf);
        }
    }

    // Total log-likelihood log P(X)
    for s in 0..s_len {
        buf[s] = log_a[[t_len - 1, s]];
    }
    let log_px = logsumexp_slice(&buf);

    // Marginal posteriors gamma[t, s] = exp(logA[t, s] + logB[t, s] - log_px)
    let mut gamma = Array2::<f64>::zeros((t_len, s_len));
    let uniform = 1.0 / s_len as f64;
    for t in 0..t_len {
        for s in 0..s_len {
            buf[s] = log_a[[t, s]] + log_b[[t, s]];
        }
        let row_lse = logsumexp_slice(&buf);
        if row_lse.is_finite() {
            for s in 0..s_len {
                let p = (buf[s] - row_lse).exp();
                gamma[[t, s]] = if p.is_finite() { p } else { 0.0 };
            }
        } else {
            for s in 0..s_len {
                gamma[[t, s]] = uniform;
            }
        }
    }

    (gamma, log_px, log_a, log_b)
}

/// Deterministic K-Means++ (farthest-first seeding) in Euclidean space, used
/// only when `min_speakers` or `max_speakers` explicitly overrides the speaker
/// count discovered automatically by VBx (mirroring `pyannote.audio`'s
/// `VBxClustering` constraint fallback).
fn deterministic_kmeans(features: &Array2<f64>, k: usize, max_iters: usize) -> Vec<usize> {
    let (t, d) = features.dim();
    if t == 0 {
        return Vec::new();
    }
    let k = k.clamp(1, t);
    if k == 1 {
        return vec![0; t];
    }

    // Farthest-first deterministic seeding: start from row 0.
    let mut centroids: Vec<Vec<f64>> = Vec::with_capacity(k);
    centroids.push((0..d).map(|c| features[[0, c]]).collect());

    let mut min_dist_sq = vec![f64::INFINITY; t];
    for _ in 1..k {
        let last = centroids.last().unwrap();
        let mut farthest_idx = 0usize;
        let mut farthest_dist = -1.0_f64;
        for r in 0..t {
            let mut d_sq = 0.0_f64;
            for c in 0..d {
                let diff = features[[r, c]] - last[c];
                d_sq += diff * diff;
            }
            if d_sq < min_dist_sq[r] {
                min_dist_sq[r] = d_sq;
            }
            if min_dist_sq[r] > farthest_dist {
                farthest_dist = min_dist_sq[r];
                farthest_idx = r;
            }
        }
        centroids.push((0..d).map(|c| features[[farthest_idx, c]]).collect());
    }

    let mut labels = vec![0usize; t];
    for _ in 0..max_iters {
        let mut changed = false;
        for r in 0..t {
            let mut best_k = 0usize;
            let mut best_d = f64::INFINITY;
            for (ci, cent) in centroids.iter().enumerate() {
                let mut d_sq = 0.0_f64;
                for c in 0..d {
                    let diff = features[[r, c]] - cent[c];
                    d_sq += diff * diff;
                }
                if d_sq < best_d {
                    best_d = d_sq;
                    best_k = ci;
                }
            }
            if labels[r] != best_k {
                labels[r] = best_k;
                changed = true;
            }
        }
        if !changed {
            break;
        }

        let mut counts = vec![0usize; k];
        let mut sums = vec![vec![0.0_f64; d]; k];
        for r in 0..t {
            let lbl = labels[r];
            counts[lbl] += 1;
            for c in 0..d {
                sums[lbl][c] += features[[r, c]];
            }
        }
        for ci in 0..k {
            if counts[ci] > 0 {
                let inv = 1.0 / counts[ci] as f64;
                for c in 0..d {
                    centroids[ci][c] = sums[ci][c] * inv;
                }
            }
        }

        // Reseed any empty cluster from the highest-error point belonging to a
        // cluster with >= 2 members so `compact_labels` does not silently drop
        // below the caller's requested `k` (e.g. `min_speakers`).
        for ci in 0..k {
            if counts[ci] != 0 {
                continue;
            }
            let mut best_r: Option<usize> = None;
            let mut best_err = -1.0_f64;
            for r in 0..t {
                let owner = labels[r];
                if counts[owner] <= 1 {
                    continue;
                }
                let mut d_sq = 0.0_f64;
                for c in 0..d {
                    let diff = features[[r, c]] - centroids[owner][c];
                    d_sq += diff * diff;
                }
                if d_sq > best_err {
                    best_err = d_sq;
                    best_r = Some(r);
                }
            }
            if let Some(r) = best_r {
                let old_owner = labels[r];
                labels[r] = ci;
                counts[old_owner] -= 1;
                counts[ci] = 1;
                for c in 0..d {
                    let v = features[[r, c]];
                    centroids[ci][c] = v;
                    sums[old_owner][c] -= v;
                    centroids[old_owner][c] = sums[old_owner][c] / counts[old_owner] as f64;
                }
            }
        }
    }

    compact_labels(&labels)
}

/// Renumber cluster IDs deterministically to contiguous `0..K` ordered by
/// first occurrence.
fn compact_labels(labels: &[usize]) -> Vec<usize> {
    let mut remap: HashMap<usize, usize> = HashMap::new();
    let mut next_id = 0usize;
    labels
        .iter()
        .map(|&old| {
            *remap.entry(old).or_insert_with(|| {
                let id = next_id;
                next_id += 1;
                id
            })
        })
        .collect()
}

/// Run Variational Bayes HMM clustering (`VBx`) in `f64` over PLDA-transformed
/// embeddings.
///
/// # Arguments
///
/// - `features`: `T x D` PLDA-transformed feature matrix (`(x0 - mu) @ tr^T`).
/// - `psi`: length-`D` non-negative diagonal between-speaker covariance (`Phi`).
/// - `init_gamma`: `T x S` initial soft speaker responsibilities (e.g. from
///   [`ahc_labels_to_soft_posteriors`]). Rows are normalized defensively.
/// - `config`: [`VbxConfig`] hyperparameters (`fa`, `fb`, `loop_p`, `max_iters`,
///   optional `min_speakers` / `max_speakers`).
pub fn vbx_cluster(
    features: &Array2<f64>,
    psi: &[f64],
    init_gamma: &Array2<f64>,
    config: &VbxConfig,
) -> Result<VbxResult, VbxError> {
    let (t_len, d_len) = features.dim();
    if d_len == 0 {
        return Err(VbxError::ShapeMismatch(
            "VBx feature matrix has 0 columns".to_string(),
        ));
    }
    if psi.len() != d_len {
        return Err(VbxError::ShapeMismatch(format!(
            "psi length {} does not match feature dim {d_len}",
            psi.len()
        )));
    }
    if !config.fa.is_finite() || config.fa <= 0.0 {
        return Err(VbxError::InvalidParameter(format!(
            "fa must be finite and > 0, got {}",
            config.fa
        )));
    }
    if !config.fb.is_finite() || config.fb <= 0.0 {
        return Err(VbxError::InvalidParameter(format!(
            "fb must be finite and > 0, got {}",
            config.fb
        )));
    }
    if !config.loop_p.is_finite() || !(0.0..1.0).contains(&config.loop_p) {
        return Err(VbxError::InvalidParameter(format!(
            "loop_p must be in [0.0, 1.0), got {}",
            config.loop_p
        )));
    }
    if config.max_iters == 0 {
        return Err(VbxError::InvalidParameter(
            "max_iters must be >= 1".to_string(),
        ));
    }
    if let (Some(min_s), Some(max_s)) = (config.min_speakers, config.max_speakers)
        && min_s > max_s
        && max_s > 0
    {
        return Err(VbxError::InvalidParameter(format!(
            "min_speakers ({min_s}) exceeds max_speakers ({max_s})"
        )));
    }
    if features.iter().any(|v| !v.is_finite()) {
        return Err(VbxError::InvalidParameter(
            "VBx input features contain non-finite values".to_string(),
        ));
    }
    if psi.iter().any(|v| !v.is_finite() || *v < 0.0) {
        return Err(VbxError::InvalidParameter(
            "VBx psi must contain finite non-negative values".to_string(),
        ));
    }

    if t_len == 0 {
        return Ok(VbxResult {
            gamma: Array2::zeros((0, 0)),
            pi: Vec::new(),
            assignments: Vec::new(),
            num_speakers: 0,
            constrained_override: false,
            elbo_history: Vec::new(),
        });
    }

    let (gt, s_len) = init_gamma.dim();
    if gt != t_len || s_len == 0 {
        return Err(VbxError::ShapeMismatch(format!(
            "init_gamma shape ({gt}, {s_len}) incompatible with features ({t_len}, {d_len})"
        )));
    }
    if init_gamma.iter().any(|v| !v.is_finite() || *v < 0.0) {
        return Err(VbxError::InvalidParameter(
            "init_gamma must contain finite non-negative values".to_string(),
        ));
    }

    if t_len == 1 {
        return Ok(VbxResult {
            gamma: Array2::from_elem((1, 1), 1.0),
            pi: vec![1.0],
            assignments: vec![0],
            num_speakers: 1,
            constrained_override: false,
            elbo_history: Vec::new(),
        });
    }

    // Defensive row-normalization of initial responsibilities.
    let mut gamma = init_gamma.clone();
    for t in 0..t_len {
        let row_sum: f64 = (0..s_len).map(|s| gamma[[t, s]]).sum();
        if row_sum > 0.0 {
            for s in 0..s_len {
                gamma[[t, s]] /= row_sum;
            }
        } else {
            let uniform = 1.0 / s_len as f64;
            for s in 0..s_len {
                gamma[[t, s]] = uniform;
            }
        }
    }

    let mut pi = vec![1.0 / s_len as f64; s_len];

    // Precompute per-frame constant term G (eq. 23), V = sqrt(Phi), rho = X * V (eq. 18).
    let d_log_2pi = (d_len as f64) * (2.0 * PI).ln();
    let mut g_const = vec![0.0_f64; t_len];
    let v_sqrt: Vec<f64> = psi.iter().map(|&p| p.sqrt()).collect();
    let mut rho = Array2::<f64>::zeros((t_len, d_len));
    for t in 0..t_len {
        let mut sq_sum = 0.0_f64;
        for d in 0..d_len {
            let x = features[[t, d]];
            sq_sum += x * x;
            rho[[t, d]] = x * v_sqrt[d];
        }
        g_const[t] = -0.5 * (sq_sum + d_log_2pi);
    }

    let fa = config.fa;
    let fb = config.fb;
    let fa_over_fb = fa / fb;
    let loop_p = config.loop_p;

    let mut inv_l = Array2::<f64>::zeros((s_len, d_len));
    let mut alpha = Array2::<f64>::zeros((s_len, d_len));
    let mut log_p = Array2::<f64>::zeros((t_len, s_len));
    let mut quad_term = vec![0.0_f64; s_len];
    let mut n_spk = vec![0.0_f64; s_len];
    let mut elbo_history = Vec::with_capacity(config.max_iters);

    for iter in 0..config.max_iters {
        // M-step: per-speaker posterior precision inverse invL (eq. 17) & mean alpha (eq. 16).
        n_spk.fill(0.0);
        for t in 0..t_len {
            for s in 0..s_len {
                n_spk[s] += gamma[[t, s]];
            }
        }

        for s in 0..s_len {
            let coeff = fa_over_fb * n_spk[s];
            for d in 0..d_len {
                inv_l[[s, d]] = 1.0 / (1.0 + coeff * psi[d]);
            }
        }

        // alpha[s, d] = (Fa/Fb) * invL[s, d] * sum_t gamma[t, s] * rho[t, d]
        alpha.fill(0.0);
        for t in 0..t_len {
            for s in 0..s_len {
                let g = gamma[[t, s]];
                if g == 0.0 {
                    continue;
                }
                for d in 0..d_len {
                    alpha[[s, d]] += g * rho[[t, d]];
                }
            }
        }
        for s in 0..s_len {
            let mut q_s = 0.0_f64;
            for d in 0..d_len {
                let a = fa_over_fb * inv_l[[s, d]] * alpha[[s, d]];
                alpha[[s, d]] = a;
                q_s += (inv_l[[s, d]] + a * a) * psi[d];
            }
            quad_term[s] = 0.5 * q_s;
        }

        // Log emission likelihoods log_p[t, s] (eq. 23).
        for t in 0..t_len {
            for s in 0..s_len {
                let mut dot = 0.0_f64;
                for d in 0..d_len {
                    dot += rho[[t, d]] * alpha[[s, d]];
                }
                log_p[[t, s]] = fa * (dot - quad_term[s] + g_const[t]);
            }
        }

        // E-step: i.i.d. GMM update when loop_p == 0.0 (pyannote community-1),
        // or full Forward-Backward HMM when loop_p > 0.0 (BUTSpeechFIT VBx).
        let log_px = if loop_p == 0.0 {
            let eps = 1e-8_f64;
            let lpi: Vec<f64> = pi.iter().map(|&p| (p.max(0.0) + eps).ln()).collect();
            let mut row_scores = vec![0.0_f64; s_len];
            let mut total_ll = 0.0_f64;
            let uniform = 1.0 / s_len as f64;
            for t in 0..t_len {
                for s in 0..s_len {
                    row_scores[s] = log_p[[t, s]] + lpi[s];
                }
                let lse = logsumexp_slice(&row_scores);
                if lse.is_finite() {
                    total_ll += lse;
                    for s in 0..s_len {
                        let p = (row_scores[s] - lse).exp();
                        gamma[[t, s]] = if p.is_finite() { p } else { 0.0 };
                    }
                } else {
                    for s in 0..s_len {
                        gamma[[t, s]] = uniform;
                    }
                }
            }
            pi.fill(0.0);
            for t in 0..t_len {
                for s in 0..s_len {
                    pi[s] += gamma[[t, s]];
                }
            }
            let pi_sum: f64 = pi.iter().sum();
            if pi_sum > 0.0 {
                for p in &mut pi {
                    *p /= pi_sum;
                }
            }
            total_ll
        } else {
            let (new_gamma, total_ll, log_a, log_b) = forward_backward_hmm(&log_p, &pi, loop_p);
            gamma = new_gamma;

            // Update speaker priors pi (eq. 24).
            if total_ll.is_finite() {
                let mut row_buf = vec![0.0_f64; s_len];
                let mut trans_acc = vec![0.0_f64; s_len];
                for t in 0..(t_len - 1) {
                    for s in 0..s_len {
                        row_buf[s] = log_a[[t, s]];
                    }
                    let lse_a = logsumexp_slice(&row_buf);
                    if !lse_a.is_finite() {
                        continue;
                    }
                    for s in 0..s_len {
                        let val = (lse_a + log_p[[t + 1, s]] + log_b[[t + 1, s]] - total_ll).exp();
                        if val.is_finite() {
                            trans_acc[s] += val;
                        }
                    }
                }
                let mut pi_new = vec![0.0_f64; s_len];
                let mut pi_sum = 0.0_f64;
                for s in 0..s_len {
                    let p = gamma[[0, s]] + (1.0 - loop_p) * pi[s] * trans_acc[s];
                    pi_new[s] = p.max(0.0);
                    pi_sum += pi_new[s];
                }
                if pi_sum > 0.0 {
                    for p in &mut pi_new {
                        *p /= pi_sum;
                    }
                    pi = pi_new;
                }
            }
            total_ll
        };

        // Variational lower bound ELBO (eq. 25).
        let mut kl_sum = 0.0_f64;
        for s in 0..s_len {
            for d in 0..d_len {
                let il = inv_l[[s, d]];
                let a = alpha[[s, d]];
                kl_sum += il.ln() - il - a * a + 1.0;
            }
        }
        let elbo = log_px + fb * 0.5 * kl_sum;
        if !elbo.is_finite() {
            break;
        }
        elbo_history.push(elbo);

        if iter > 0 && elbo_history.len() >= 2 {
            let delta = elbo - elbo_history[elbo_history.len() - 2];
            if delta < config.epsilon {
                break;
            }
        }
    }

    // Identify surviving speakers with weight > speaker_prune_threshold.
    let mut active_cols: Vec<usize> = pi
        .iter()
        .enumerate()
        .filter_map(|(s, &w)| (w > config.speaker_prune_threshold).then_some(s))
        .collect();
    if active_cols.is_empty() {
        let best = pi
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        active_cols.push(best);
    }

    // Hard assignments restricted to surviving VBx speakers.
    let mut raw_assignments = Vec::with_capacity(t_len);
    let mut col_has_hard_win = vec![false; s_len];
    for t in 0..t_len {
        let best_s = active_cols
            .iter()
            .copied()
            .max_by(|&a, &b| {
                gamma[[t, a]]
                    .total_cmp(&gamma[[t, b]])
                    .then_with(|| b.cmp(&a))
            })
            .unwrap_or(active_cols[0]);
        col_has_hard_win[best_s] = true;
        raw_assignments.push(best_s);
    }

    // Prune zombie VBx components (`pi[s] > threshold` with 0 hard assignment
    // wins) so downstream centroid builders cannot emit phantom speakers or
    // exceed `max_speakers`.
    let mut pruned_pi_sum = 0.0_f64;
    for s in 0..s_len {
        if !col_has_hard_win[s] {
            pi[s] = 0.0;
        } else {
            pruned_pi_sum += pi[s];
        }
    }
    if pruned_pi_sum > 0.0 {
        for p in &mut pi {
            *p /= pruned_pi_sum;
        }
    } else {
        let winners = col_has_hard_win.iter().filter(|&&w| w).count().max(1);
        let share = 1.0 / winners as f64;
        for (s, &won) in col_has_hard_win.iter().enumerate() {
            pi[s] = if won { share } else { 0.0 };
        }
    }

    let mut assignments = compact_labels(&raw_assignments);
    let mut num_speakers = assignments.iter().copied().max().map_or(0, |m| m + 1);

    // Enforce optional min_speakers / max_speakers bounds if VBx's automatic
    // speaker count fell outside the caller's requested interval.
    let mut target_speakers: Option<usize> = None;
    if let Some(min_s) = config.min_speakers.filter(|&m| m > 0) {
        let clamped_min = min_s.min(t_len);
        if num_speakers < clamped_min {
            target_speakers = Some(clamped_min);
        }
    }
    if let Some(max_s) = config.max_speakers.filter(|&m| m > 0)
        && num_speakers > max_s
    {
        target_speakers = Some(max_s);
    }

    let mut constrained_override = false;
    if let Some(target_k) = target_speakers
        && target_k != num_speakers
    {
        assignments = deterministic_kmeans(features, target_k, 30);
        num_speakers = assignments.iter().copied().max().map_or(0, |m| m + 1);
        constrained_override = true;
    }

    Ok(VbxResult {
        gamma,
        pi,
        assignments,
        num_speakers,
        constrained_override,
        elbo_history,
    })
}

/// Select the surviving VBx component columns eligible for soft-responsibility
/// speaker centroids, excluding zombie components (`pi[s] > prune_threshold` that
/// win zero hard assignments in `gamma`) and enforcing `max_speakers`.
///
/// Returns an empty `Vec` if `vbx_res.constrained_override` is true or if the
/// filtered column count would exceed `max_speakers` (signalling the caller to
/// use hard-assignment centroids capped at `vbx_res.num_speakers`).
pub(crate) fn select_vbx_natural_columns(
    vbx_res: &VbxResult,
    prune_threshold: f64,
    max_speakers: Option<usize>,
) -> Vec<usize> {
    if vbx_res.constrained_override {
        return Vec::new();
    }
    let candidate_cols: Vec<usize> = vbx_res
        .pi
        .iter()
        .enumerate()
        .filter_map(|(s, &w)| (w > prune_threshold).then_some(s))
        .collect();
    if candidate_cols.is_empty() {
        return Vec::new();
    }

    let (t_len, s_len) = vbx_res.gamma.dim();
    let mut has_win = vec![false; s_len];
    for t in 0..t_len {
        if let Some(best_s) = candidate_cols
            .iter()
            .copied()
            .filter(|&c| c < s_len)
            .max_by(|&a, &b| {
                vbx_res.gamma[[t, a]]
                    .total_cmp(&vbx_res.gamma[[t, b]])
                    .then_with(|| b.cmp(&a))
            })
        {
            has_win[best_s] = true;
        }
    }

    let active: Vec<usize> = candidate_cols
        .into_iter()
        .filter(|&c| c < s_len && has_win[c])
        .collect();

    if let Some(max_s) = max_speakers.filter(|&m| m > 0)
        && active.len() > max_s
    {
        return Vec::new();
    }
    active
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a valid NumPy `.npy` v1.0 or v2.0 buffer for round-trip tests.
    fn encode_npy_f64(shape: &[usize], data: &[f64], fortran_order: bool, version: u8) -> Vec<u8> {
        let shape_str = match shape.len() {
            0 => "()".to_string(),
            1 => format!("({},)", shape[0]),
            _ => {
                let parts: Vec<String> = shape.iter().map(usize::to_string).collect();
                format!("({})", parts.join(", "))
            }
        };
        let order_str = if fortran_order { "True" } else { "False" };
        let mut header =
            format!("{{'descr': '<f8', 'fortran_order': {order_str}, 'shape': {shape_str}, }}")
                .into_bytes();
        let preamble_len = if version == 1 { 10 } else { 12 };
        while (preamble_len + header.len() + 1) % 64 != 0 {
            header.push(b' ');
        }
        header.push(b'\n');

        let mut out = Vec::new();
        out.extend_from_slice(NPY_MAGIC);
        out.push(version);
        out.push(0);
        if version == 1 {
            out.extend_from_slice(&(header.len() as u16).to_le_bytes());
        } else {
            out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(&header);
        for &v in data {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn encode_npy_f32(
        shape: &[usize],
        data: &[f32],
        fortran_order: bool,
        big_endian: bool,
        version: u8,
    ) -> Vec<u8> {
        let shape_str = match shape.len() {
            0 => "()".to_string(),
            1 => format!("({},)", shape[0]),
            _ => {
                let parts: Vec<String> = shape.iter().map(usize::to_string).collect();
                format!("({})", parts.join(", "))
            }
        };
        let descr = if big_endian { ">f4" } else { "<f4" };
        let order_str = if fortran_order { "True" } else { "False" };
        let mut header =
            format!("{{'descr': '{descr}', 'fortran_order': {order_str}, 'shape': {shape_str}, }}")
                .into_bytes();
        let preamble_len = if version == 1 { 10 } else { 12 };
        while (preamble_len + header.len() + 1) % 64 != 0 {
            header.push(b' ');
        }
        header.push(b'\n');

        let mut out = Vec::new();
        out.extend_from_slice(NPY_MAGIC);
        out.push(version);
        out.push(0);
        if version == 1 {
            out.extend_from_slice(&(header.len() as u16).to_le_bytes());
        } else {
            out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(&header);
        for &v in data {
            if big_endian {
                out.extend_from_slice(&v.to_be_bytes());
            } else {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        out
    }

    /// Build a minimal valid ZIP_STORED `.npz` archive in memory.
    fn encode_npz_stored(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central_dir = Vec::new();

        for (name, payload) in entries {
            let local_off = out.len() as u32;
            let name_bytes = name.as_bytes();
            let size = payload.len() as u32;

            // Local file header (30 bytes + name)
            out.extend_from_slice(&ZIP_LOCAL_FILE_HEADER_SIG.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&ZIP_METHOD_STORED.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // mod time
            out.extend_from_slice(&0u16.to_le_bytes()); // mod date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (unused by reader)
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(payload);

            // Central directory header (46 bytes + name)
            central_dir.extend_from_slice(&ZIP_CENTRAL_DIR_SIG.to_le_bytes());
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // flags
            central_dir.extend_from_slice(&ZIP_METHOD_STORED.to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod time
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // mod date
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // crc32
            central_dir.extend_from_slice(&size.to_le_bytes());
            central_dir.extend_from_slice(&size.to_le_bytes());
            central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
            central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central_dir.extend_from_slice(&local_off.to_le_bytes());
            central_dir.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = central_dir.len() as u32;
        let count = entries.len() as u16;
        out.extend_from_slice(&central_dir);

        // End of central directory (22 bytes)
        out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn npy_round_trip_v1_v2_f32_f64_c_and_fortran_order() {
        // 1D f64 v1
        let npy_1d = encode_npy_f64(&[3], &[1.5, -2.25, 4.0], false, 1);
        let parsed = parse_npy(&npy_1d).unwrap();
        assert_eq!(parsed.shape, vec![3]);
        assert_eq!(parsed.data, vec![1.5, -2.25, 4.0]);

        // 2D f32 v2 C-order
        let npy_2d_c = encode_npy_f32(&[2, 3], &[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], false, false, 2);
        let parsed = parse_npy(&npy_2d_c).unwrap();
        assert_eq!(parsed.shape, vec![2, 3]);
        assert_eq!(parsed.data, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);

        // 2D f32 big-endian Fortran-order: matrix [[1, 2, 3], [4, 5, 6]] stored column-major as [1, 4, 2, 5, 3, 6]
        let npy_2d_f = encode_npy_f32(&[2, 3], &[1.0, 4.0, 2.0, 5.0, 3.0, 6.0], true, true, 1);
        let parsed = parse_npy(&npy_2d_f).unwrap();
        assert_eq!(parsed.shape, vec![2, 3]);
        assert_eq!(parsed.data, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
    }

    #[test]
    fn npz_plda_round_trip_and_transform_matches_formula() {
        // Synthetic 4 -> 2 PLDA model where psi is deliberately unsorted to test sorting.
        let mean1 = vec![0.5, -0.5, 0.0, 0.0];
        let lda = vec![1.0f32, 0.0, 0.0, 1.0, 0.5, -0.5, 0.0, 0.5]; // 4x2 C-order
        let mean2 = vec![0.1f32, -0.1];

        let mu = vec![0.2, -0.2];
        // Row 0 has smaller psi (2.0), row 1 has larger psi (10.0) -> should swap rows!
        let tr = vec![0.0, 2.0, 3.0, 0.0];
        let psi = vec![2.0, 10.0];

        let xvec_npz = encode_npz_stored(&[
            ("mean1.npy", encode_npy_f64(&[4], &mean1, false, 1)),
            ("mean2.npy", encode_npy_f32(&[2], &mean2, false, false, 1)),
            ("lda.npy", encode_npy_f32(&[4, 2], &lda, false, false, 1)),
        ]);
        let plda_npz = encode_npz_stored(&[
            ("mu.npy", encode_npy_f64(&[2], &mu, false, 1)),
            ("tr.npy", encode_npy_f64(&[2, 2], &tr, false, 2)),
            ("psi.npy", encode_npy_f64(&[2], &psi, false, 1)),
        ]);

        let model = PldaModel::from_npz_bytes(&xvec_npz, &plda_npz).unwrap();
        assert_eq!(model.input_dim(), 4);
        assert_eq!(model.plda_dim(), 2);
        assert_eq!(model.psi(), &[10.0, 2.0]);

        let x = vec![vec![1.5, 0.5, 1.0, 0.0]];
        let xvec = model.transform_xvec(&x).unwrap();
        // Verify L2 norm of xvec equals sqrt(D_lda) = sqrt(2).
        let norm_xvec = (xvec[[0, 0]].powi(2) + xvec[[0, 1]].powi(2)).sqrt();
        assert!((norm_xvec - 2.0_f64.sqrt()).abs() < 1e-10);

        let fea = model.transform(&x).unwrap();
        // Because rows of tr were sorted descending by psi:
        // sorted tr row 0 = [3.0, 0.0], row 1 = [0.0, 2.0].
        let exp0 = (xvec[[0, 0]] - 0.2) * 3.0;
        let exp1 = (xvec[[0, 1]] - (-0.2)) * 2.0;
        assert!((fea[[0, 0]] - exp0).abs() < 1e-10);
        assert!((fea[[0, 1]] - exp1).abs() < 1e-10);
    }

    #[test]
    fn npz_rejects_corrupt_and_unsupported_compression() {
        assert!(parse_npz(b"not a zip").is_err());

        // Patch compression method to 8 (DEFLATE) in a stored archive.
        let mut bad = encode_npz_stored(&[("a.npy", encode_npy_f64(&[1], &[1.0], false, 1))]);
        // Find central directory signature and flip method field (offset + 10) to 8.
        let cd_pos = bad
            .windows(4)
            .position(|w| w == ZIP_CENTRAL_DIR_SIG.to_le_bytes())
            .unwrap();
        bad[cd_pos + 10] = 8;
        let err = parse_npz(&bad).unwrap_err();
        assert!(matches!(err, VbxError::UnsupportedCompression(8)));
    }

    /// Generate synthetic clustered PLDA features for `num_speakers` speakers with
    /// deterministic small intra-speaker jitter.
    fn synthetic_speaker_features(
        speaker_centers: &[&[f64]],
        repeats_per_speaker: usize,
    ) -> (Array2<f64>, Vec<usize>) {
        let d = speaker_centers[0].len();
        let t = speaker_centers.len() * repeats_per_speaker;
        let mut features = Array2::<f64>::zeros((t, d));
        let mut truth = Vec::with_capacity(t);
        let mut row = 0;
        for (spk, center) in speaker_centers.iter().enumerate() {
            for r in 0..repeats_per_speaker {
                for c in 0..d {
                    // Small deterministic sinusoidal jitter well inside within-class variance.
                    let jitter = 0.08 * ((row * 7 + c * 13 + r * 3) as f64).sin();
                    features[[row, c]] = center[c] + jitter;
                }
                truth.push(spk);
                row += 1;
            }
        }
        (features, truth)
    }

    #[test]
    fn vbx_converges_cleanly_on_two_speakers_both_gmm_and_hmm() {
        let centers: [&[f64]; 2] = [&[4.0, 0.0, 0.0, 0.0], &[0.0, 4.0, 0.0, 0.0]];
        let (features, truth) = synthetic_speaker_features(&centers, 10);
        let psi = vec![10.0, 8.0, 2.0, 1.0];

        // Over-segmented initialization (4 clusters) -> VBx must prune down to 2!
        let over_init: Vec<usize> = (0..20).map(|i| i / 5).collect();
        let init_gamma = ahc_labels_to_soft_posteriors(&over_init, 7.0);

        for loop_p in [0.0, 0.85] {
            let cfg = VbxConfig {
                fa: 0.3,
                fb: 1.5,
                loop_p,
                max_iters: 30,
                ..VbxConfig::default()
            };
            let res = vbx_cluster(&features, &psi, &init_gamma, &cfg).unwrap();
            assert!(!res.constrained_override);
            assert_eq!(
                res.num_speakers, 2,
                "loop_p={loop_p} should prune to 2 speakers, pi={:?}",
                res.pi
            );
            // Every pair from same truth speaker shares label; different truth speakers differ.
            for i in 0..truth.len() {
                for j in (i + 1)..truth.len() {
                    assert_eq!(
                        res.assignments[i] == res.assignments[j],
                        truth[i] == truth[j],
                        "mismatch at ({i}, {j}) for loop_p={loop_p}"
                    );
                }
            }
            // Verify responsibilities are valid probabilities summing to 1.
            for r in 0..features.nrows() {
                let s: f64 = res.gamma.row(r).sum();
                assert!((s - 1.0).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn vbx_converges_cleanly_on_three_speakers() {
        let centers: [&[f64]; 3] = [
            &[4.5, 0.0, 0.0, 0.0],
            &[0.0, 4.5, 0.0, 0.0],
            &[0.0, 0.0, 4.5, 0.0],
        ];
        let (features, truth) = synthetic_speaker_features(&centers, 8);
        let psi = vec![12.0, 10.0, 9.0, 1.0];
        let over_init: Vec<usize> = (0..24).map(|i| i / 4).collect();
        let init_gamma = ahc_labels_to_soft_posteriors(&over_init, 7.0);

        let cfg = VbxConfig {
            fa: 0.3,
            fb: 1.5,
            loop_p: 0.0,
            max_iters: 30,
            ..VbxConfig::default()
        };
        let res = vbx_cluster(&features, &psi, &init_gamma, &cfg).unwrap();
        assert_eq!(res.num_speakers, 3);
        for i in 0..truth.len() {
            for j in (i + 1)..truth.len() {
                assert_eq!(
                    res.assignments[i] == res.assignments[j],
                    truth[i] == truth[j]
                );
            }
        }
    }

    #[test]
    fn vbx_single_speaker_stability_without_false_splits() {
        let centers: [&[f64]; 1] = [&[2.5, -1.5, 0.8, 0.2]];
        let (features, _) = synthetic_speaker_features(&centers, 16);
        let psi = vec![8.0, 6.0, 3.0, 1.0];

        // Start with 4 bogus AHC clusters on a single speaker's audio.
        let over_init: Vec<usize> = (0..16).map(|i| i % 4).collect();
        let init_gamma = ahc_labels_to_soft_posteriors(&over_init, 7.0);

        let cfg = VbxConfig {
            fa: 0.07,
            fb: 0.8,
            loop_p: 0.0,
            max_iters: 30,
            ..VbxConfig::default()
        };
        let res = vbx_cluster(&features, &psi, &init_gamma, &cfg).unwrap();
        assert_eq!(
            res.num_speakers, 1,
            "Single speaker must collapse to 1 without false splits (pi={:?})",
            res.pi
        );
        assert!(res.assignments.iter().all(|&a| a == 0));
    }

    #[test]
    fn vbx_respects_max_and_min_speakers_constraints() {
        let centers: [&[f64]; 3] = [
            &[5.0, 0.0, 0.0, 0.0],
            &[0.0, 5.0, 0.0, 0.0],
            &[0.0, 0.0, 5.0, 0.0],
        ];
        let (features, _) = synthetic_speaker_features(&centers, 6);
        let psi = vec![12.0, 10.0, 8.0, 1.0];
        let init_gamma =
            ahc_labels_to_soft_posteriors(&(0..18).map(|i| i / 6).collect::<Vec<_>>(), 7.0);

        // Cap at max_speakers = 2
        let cfg_max = VbxConfig {
            fa: 0.3,
            fb: 1.0,
            max_speakers: Some(2),
            ..VbxConfig::default()
        };
        let res_max = vbx_cluster(&features, &psi, &init_gamma, &cfg_max).unwrap();
        assert!(res_max.num_speakers <= 2);
        assert!(res_max.constrained_override);
        assert!(res_max.assignments.iter().all(|&a| a < 2));

        // Force min_speakers = 4 on 3-cluster data
        let cfg_min = VbxConfig {
            fa: 0.3,
            fb: 1.0,
            min_speakers: Some(4),
            ..VbxConfig::default()
        };
        let res_min = vbx_cluster(&features, &psi, &init_gamma, &cfg_min).unwrap();
        assert_eq!(res_min.num_speakers, 4);
        assert!(res_min.constrained_override);

        // When bounds already contain VBx's natural count (3), no override fires.
        let cfg_fit = VbxConfig {
            fa: 0.3,
            fb: 1.0,
            min_speakers: Some(2),
            max_speakers: Some(4),
            ..VbxConfig::default()
        };
        let res_fit = vbx_cluster(&features, &psi, &init_gamma, &cfg_fit).unwrap();
        assert_eq!(res_fit.num_speakers, 3);
        assert!(!res_fit.constrained_override);
    }

    #[test]
    fn vbx_numerical_stability_on_zero_and_near_identical_vectors() {
        // All-zero vectors
        let zeros = Array2::<f64>::zeros((8, 6));
        let psi = vec![5.0, 4.0, 3.0, 2.0, 1.0, 0.5];
        let init_gamma = ahc_labels_to_soft_posteriors(&[0, 1, 0, 1, 2, 2, 0, 1], 7.0);

        for loop_p in [0.0, 0.9] {
            let cfg = VbxConfig {
                loop_p,
                ..VbxConfig::default()
            };
            let res = vbx_cluster(&zeros, &psi, &init_gamma, &cfg).unwrap();
            assert!(res.gamma.iter().all(|v| v.is_finite()));
            assert!(res.pi.iter().all(|v| v.is_finite()));
            assert!(res.elbo_history.iter().all(|v| v.is_finite()));
            assert_eq!(res.assignments.len(), 8);
        }

        // Near-identical vectors (1e-12 perturbations)
        let mut near_id = Array2::<f64>::from_elem((10, 4), 1.0);
        for r in 0..10 {
            near_id[[r, 0]] += (r as f64) * 1e-12;
        }
        let init_gamma2 = ahc_labels_to_soft_posteriors(&[0, 1, 0, 1, 0, 1, 0, 1, 0, 1], 7.0);
        let res = vbx_cluster(
            &near_id,
            &[5.0, 4.0, 3.0, 2.0],
            &init_gamma2,
            &VbxConfig::default(),
        )
        .unwrap();
        assert!(res.gamma.iter().all(|v| v.is_finite()));
        assert_eq!(res.num_speakers, 1);

        // Zero-norm raw embedding through PLDA transform must not produce NaN.
        let model = PldaModel::from_parts(
            vec![0.0; 4],
            Array2::from_shape_vec((4, 2), vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0]).unwrap(),
            vec![0.0; 2],
            vec![0.0; 2],
            Array2::eye(2),
            vec![2.0, 1.0],
        )
        .unwrap();
        let transformed = model.transform(&[vec![0.0; 4]]).unwrap();
        assert!(transformed.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn ahc_clusters_orthogonal_speakers_and_merges_close_ones() {
        let embs = vec![
            vec![1.0, 0.0, 0.0],
            vec![0.99, 0.05, 0.0],
            vec![0.0, 1.0, 0.0],
            vec![0.04, 0.99, 0.0],
        ];
        let labels = ahc_cluster(&embs, 0.6).unwrap();
        assert_eq!(labels, vec![0, 0, 1, 1]);
    }

    /// Naive O(N^3 * D) centroid-linkage reference for verifying exact
    /// equivalence of the O(N^2 * D) Lance-Williams implementation.
    fn ahc_cluster_naive_reference(embeddings: &[Vec<f64>], threshold: f64) -> Vec<usize> {
        let n = embeddings.len();
        let dim = embeddings[0].len();
        let mut clusters: Vec<(Vec<usize>, Vec<f64>)> = embeddings
            .iter()
            .enumerate()
            .map(|(idx, emb)| {
                let norm = emb.iter().map(|&v| v * v).sum::<f64>().sqrt();
                let normed = if norm > 0.0 {
                    emb.iter().map(|&v| v / norm).collect()
                } else {
                    vec![0.0; dim]
                };
                (vec![idx], normed)
            })
            .collect();
        let thresh_sq = threshold * threshold;
        while clusters.len() > 1 {
            let mut best_pair = None;
            let mut best_d = f64::INFINITY;
            for i in 0..clusters.len() {
                for j in (i + 1)..clusters.len() {
                    let d: f64 = clusters[i]
                        .1
                        .iter()
                        .zip(clusters[j].1.iter())
                        .map(|(&a, &b)| (a - b) * (a - b))
                        .sum();
                    if d < best_d {
                        best_d = d;
                        best_pair = Some((i, j));
                    }
                }
            }
            if best_d > thresh_sq {
                break;
            }
            let (i, j) = best_pair.unwrap();
            let (mj, cj) = clusters.remove(j);
            let (mi, ci) = &mut clusters[i];
            let wi = mi.len() as f64;
            let wj = mj.len() as f64;
            let wt = wi + wj;
            for (a, b) in ci.iter_mut().zip(cj.iter()) {
                *a = (*a * wi + *b * wj) / wt;
            }
            mi.extend(mj);
        }
        for (m, _) in &mut clusters {
            m.sort_unstable();
        }
        clusters.sort_by_key(|(m, _)| m[0]);
        let mut labels = vec![0usize; n];
        for (cid, (m, _)) in clusters.iter().enumerate() {
            for &idx in m {
                labels[idx] = cid;
            }
        }
        labels
    }

    #[test]
    fn ahc_optimized_matches_naive_reference_and_scales_to_large_n() {
        // 1. Exact equivalence across 60 embeddings in 32-D with 4 speakers + zero/duplicate edge cases.
        let dim = 32;
        let mut embs = Vec::with_capacity(60);
        for i in 0..56 {
            let spk = i % 4;
            let mut v = vec![0.0_f64; dim];
            v[spk * 4] = 1.0;
            v[spk * 4 + 1] = 0.5;
            for (d, slot) in v.iter_mut().enumerate() {
                *slot += 0.12 * ((i * 17 + d * 31) as f64).sin();
            }
            embs.push(v);
        }
        // Add duplicate and zero vectors to stress tie-breaking.
        embs.push(embs[0].clone());
        embs.push(embs[1].clone());
        embs.push(vec![0.0; dim]);
        embs.push(vec![0.0; dim]);

        for &thresh in &[0.3, 0.6, 1.0, 1.4] {
            let fast = ahc_cluster(&embs, thresh).unwrap();
            let naive = ahc_cluster_naive_reference(&embs, thresh);
            assert_eq!(
                fast, naive,
                "optimized AHC diverged from naive reference at threshold={thresh}"
            );
        }

        // 2. Large-N runtime regression guard (N = 1,024, D = 64 — previously O(N^3 * D) stall).
        let n_large = 1_024;
        let d_large = 64;
        let mut large_embs = Vec::with_capacity(n_large);
        for i in 0..n_large {
            let spk = i % 3;
            let mut v = vec![0.0_f64; d_large];
            v[spk * 8] = 1.0;
            for (d, slot) in v.iter_mut().enumerate() {
                *slot += 0.05 * ((i * 13 + d * 7) as f64).sin();
            }
            large_embs.push(v);
        }
        let start = std::time::Instant::now();
        let labels = ahc_cluster(&large_embs, 0.6).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(labels.len(), n_large);
        let num_clusters = labels.iter().copied().max().unwrap_or(0) + 1;
        assert_eq!(num_clusters, 3, "expected 3 clusters on 3-speaker large_N");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "AHC on N={n_large} took {elapsed:?}, expected O(N^2 * D) speed"
        );
    }

    #[test]
    fn select_vbx_natural_columns_filters_zombie_components_and_enforces_max_speakers() {
        // Synthetic VbxResult where column 2 has pi = 1e-4 (> 1e-7) but wins 0
        // argmax assignments (zombie speaker).
        let gamma = Array2::from_shape_vec(
            (4, 3),
            vec![
                0.98, 0.01, 0.01, // wins col 0
                0.97, 0.02, 0.01, // wins col 0
                0.01, 0.98, 0.01, // wins col 1
                0.02, 0.97, 0.01, // wins col 1
            ],
        )
        .unwrap();
        let res = VbxResult {
            gamma,
            pi: vec![0.50, 0.4999, 0.0001],
            assignments: vec![0, 0, 1, 1],
            num_speakers: 2,
            constrained_override: false,
            elbo_history: vec![-1.0],
        };

        // Zombie column 2 must be filtered out even when max_speakers is None or Some(2).
        assert_eq!(select_vbx_natural_columns(&res, 1e-7, None), vec![0, 1]);
        assert_eq!(select_vbx_natural_columns(&res, 1e-7, Some(2)), vec![0, 1]);
        // If active winners still exceed max_speakers, return empty to force hard-assignment cap.
        assert!(select_vbx_natural_columns(&res, 1e-7, Some(1)).is_empty());
    }

    #[test]
    fn vbx_guards_neg_inf_logsumexp_underflow_and_reseeds_empty_kmeans_clusters() {
        // 1. Extreme-magnitude features that underflow log_p / logsumexp to -inf
        //    must NEVER poison gamma, pi, or elbo with NaN.
        let extreme = Array2::from_shape_vec(
            (6, 2),
            vec![
                1e200, 0.0, 1e200, 1.0, -1e200, 0.0, -1e200, 1.0, 0.0, 1e200, 1.0, 1e200,
            ],
        )
        .unwrap();
        let psi = vec![10.0, 10.0];
        let init_gamma = ahc_labels_to_soft_posteriors(&[0, 0, 1, 1, 2, 2], 7.0);
        for loop_p in [0.0, 0.85] {
            let cfg = VbxConfig {
                loop_p,
                max_iters: 10,
                ..VbxConfig::default()
            };
            let res = vbx_cluster(&extreme, &psi, &init_gamma, &cfg).unwrap();
            assert!(
                res.gamma.iter().all(|v| v.is_finite()),
                "non-finite gamma on underflow (loop_p={loop_p})"
            );
            assert!(
                res.pi.iter().all(|v| v.is_finite()),
                "non-finite pi on underflow (loop_p={loop_p})"
            );
            assert!(
                res.elbo_history.iter().all(|v| v.is_finite()),
                "non-finite elbo on underflow (loop_p={loop_p})"
            );
        }

        // 2. deterministic_kmeans with k == distinct points must reseed any
        //    empty cluster instead of collapsing below min_speakers.
        let pts = Array2::from_shape_vec(
            (6, 2),
            vec![
                0.0, 0.0, // cluster 0
                0.01, 0.0, // near 0
                0.02, 0.0, // near 0
                10.0, 0.0, // far
                10.01, 0.0, // near 10
                5.0, 0.0, // midpoint that can get stolen during updates
            ],
        )
        .unwrap();
        let labels = deterministic_kmeans(&pts, 4, 30);
        let distinct: std::collections::HashSet<usize> = labels.iter().copied().collect();
        assert_eq!(
            distinct.len(),
            4,
            "deterministic_kmeans must preserve requested k=4 clusters when >=4 distinct points exist: {labels:?}"
        );
    }
}
