//! The VIBE v1 weights built into the server, decoded from the blob `scripts/vibe_model.py` writes.
//!
//! The blob starts with `PHVIBE\0\x01` and a little-endian `u32` tensor count. Each tensor is a one-byte name length,
//! the ASCII name, a one-byte element type (1 = f16, 2 = f32, 3 = u16), a one-byte rank, one `u32` per dimension,
//! then its little-endian elements.

use std::collections::HashMap;

const BLOB: &[u8] = include_bytes!("../../resources/vibe/vibe-small-v1.bin");
const MAGIC: &[u8] = b"PHVIBE\0\x01";
const HALF: u8 = 1;
const SINGLE: u8 = 2;
const INDEX: u8 = 3;

/// Named tensors, each taken out once by the layer that owns it.
pub(super) struct Weights {
    tensors: HashMap<String, Tensor>,
}

struct Tensor {
    shape: Vec<usize>,
    values: Values,
}

enum Values {
    Float(Vec<f32>),
    Index(Vec<u16>),
}

impl Weights {
    pub(super) fn builtin() -> Result<Self, String> {
        Self::parse(BLOB)
    }

    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = Reader(bytes);
        if reader.take(MAGIC.len())? != MAGIC {
            return Err("VIBE weights have an unknown format".into());
        }

        let count = reader.u32()?;
        let mut tensors = HashMap::new();
        for _ in 0..count {
            let (name, tensor) = reader.tensor()?;
            if tensors.insert(name, tensor).is_some() {
                return Err("VIBE weights repeat a tensor".into());
            }
        }

        if !reader.0.is_empty() {
            return Err("VIBE weights have trailing bytes".into());
        }

        Ok(Self { tensors })
    }

    /// Removes a floating-point tensor, checking it has the shape the layer expects.
    pub(super) fn floats(&mut self, name: &str, shape: &[usize]) -> Result<Vec<f32>, String> {
        match self.take(name, shape)? {
            Values::Float(values) => Ok(values),
            Values::Index(_) => Err(format!("VIBE weight {name} is not floating-point")),
        }
    }

    pub(super) fn indices(&mut self, name: &str, shape: &[usize]) -> Result<Vec<u16>, String> {
        match self.take(name, shape)? {
            Values::Index(values) => Ok(values),
            Values::Float(_) => Err(format!("VIBE weight {name} is not an index table")),
        }
    }

    /// Confirms every tensor in the blob was used, so a renamed layer cannot be skipped silently.
    pub(super) fn finish(self) -> Result<(), String> {
        match self.tensors.keys().next() {
            Some(name) => Err(format!("VIBE weight {name} is not used")),
            None => Ok(()),
        }
    }

    fn take(&mut self, name: &str, shape: &[usize]) -> Result<Values, String> {
        let tensor = self.tensors.remove(name).ok_or_else(|| format!("VIBE weight {name} is missing"))?;
        if tensor.shape != shape {
            return Err(format!("VIBE weight {name} has shape {:?}, expected {shape:?}", tensor.shape));
        }

        Ok(tensor.values)
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], String> {
        if length > self.0.len() {
            return Err("VIBE weights end early".into());
        }

        let (head, rest) = self.0.split_at(length);
        self.0 = rest;

        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn tensor(&mut self) -> Result<(String, Tensor), String> {
        let name_length = usize::from(self.u8()?);
        let name = String::from_utf8(self.take(name_length)?.to_vec()).map_err(|_| "VIBE weight name is not text")?;
        let kind = self.u8()?;
        let rank = self.u8()?;
        let shape = (0..rank).map(|_| Ok(self.u32()? as usize)).collect::<Result<Vec<_>, String>>()?;
        let count = shape
            .iter()
            .try_fold(1usize, |total, size| total.checked_mul(*size))
            .ok_or("VIBE weight is too large")?;

        let values = match kind {
            HALF => Values::Float(
                self.elements(count, 2)?
                    .chunks_exact(2)
                    .map(|bytes| half(u16::from_le_bytes([bytes[0], bytes[1]])))
                    .collect(),
            ),
            SINGLE => Values::Float(
                self.elements(count, 4)?
                    .chunks_exact(4)
                    .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
                    .collect(),
            ),
            INDEX => Values::Index(
                self.elements(count, 2)?
                    .chunks_exact(2)
                    .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
                    .collect(),
            ),
            _ => return Err(format!("VIBE weight {name} has an unknown element type")),
        };
        if let Values::Float(values) = &values {
            if !values.iter().all(|value| value.is_finite()) {
                return Err(format!("VIBE weight {name} is not finite"));
            }
        }

        Ok((name, Tensor { shape, values }))
    }

    fn elements(&mut self, count: usize, width: usize) -> Result<&'a [u8], String> {
        self.take(count.checked_mul(width).ok_or("VIBE weight is too large")?)
    }
}

/// An IEEE 754 half-precision value. Every half-precision value is exact in single precision.
fn half(bits: u16) -> f32 {
    let exponent = i32::from((bits >> 10) & 0x1f);
    let fraction = f32::from(bits & 0x3ff);
    let magnitude = match exponent {
        0 => fraction * 2f32.powi(-24),
        31 if fraction == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15),
    };

    if bits & 0x8000 == 0 {
        magnitude
    } else {
        -magnitude
    }
}
