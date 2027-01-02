//! Zero-dependency MessagePack (RFC-style v5 spec) encoder and decoder for `SWBBuildService`.
//!
//! Supports all MessagePack value families (`nil`, `bool`, positive/negative `fixint`,
//! `int8/16/32/64`, `uint8/16/32/64`, `float32/64`, `fixstr`/`str8/16/32`, `bin8/16/32`,
//! `fixarray`/`array16/32`, `fixmap`/`map16/32`) mapped cleanly onto [`crate::json::JsonValue`].

use crate::json::JsonValue;
use std::collections::BTreeMap;

/// Encodes a [`JsonValue`] into canonical MessagePack bytes.
pub fn encode_msgpack(val: &JsonValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    write_val(val, &mut out);
    out
}

/// Decodes a complete MessagePack payload into a [`JsonValue`].
pub fn decode_msgpack(bytes: &[u8]) -> Result<JsonValue, String> {
    let mut dec = Decoder { bytes, pos: 0 };
    let val = dec.read_val(0)?;
    if dec.pos != bytes.len() {
        return Err(format!(
            "trailing {} byte(s) after MessagePack value",
            bytes.len() - dec.pos
        ));
    }
    Ok(val)
}

fn write_val(val: &JsonValue, out: &mut Vec<u8>) {
    match val {
        JsonValue::Null => out.push(0xC0),
        JsonValue::Bool(false) => out.push(0xC2),
        JsonValue::Bool(true) => out.push(0xC3),
        JsonValue::Number(n) => {
            if n.is_finite()
                && n.fract() == 0.0
                && (-9_007_199_254_740_992.0..=9_007_199_254_740_992.0).contains(n)
            {
                if *n >= 0.0 {
                    write_uint(*n as u64, out);
                } else {
                    write_int(*n as i64, out);
                }
            } else {
                out.push(0xCB);
                out.extend_from_slice(&n.to_be_bytes());
            }
        }
        JsonValue::String(s) => write_str(s, out),
        JsonValue::Array(arr) => {
            let len = arr.len();
            if len <= 15 {
                out.push(0x90 | (len as u8));
            } else if len <= u16::MAX as usize {
                out.push(0xDC);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                out.push(0xDD);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            for item in arr {
                write_val(item, out);
            }
        }
        JsonValue::Object(map) => {
            let len = map.len();
            if len <= 15 {
                out.push(0x80 | (len as u8));
            } else if len <= u16::MAX as usize {
                out.push(0xDE);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                out.push(0xDF);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            for (k, v) in map {
                write_str(k, out);
                write_val(v, out);
            }
        }
    }
}

fn write_uint(v: u64, out: &mut Vec<u8>) {
    if v <= 0x7F {
        out.push(v as u8);
    } else if v <= u8::MAX as u64 {
        out.push(0xCC);
        out.push(v as u8);
    } else if v <= u16::MAX as u64 {
        out.push(0xCD);
        out.extend_from_slice(&(v as u16).to_be_bytes());
    } else if v <= u32::MAX as u64 {
        out.push(0xCE);
        out.extend_from_slice(&(v as u32).to_be_bytes());
    } else {
        out.push(0xCF);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn write_int(v: i64, out: &mut Vec<u8>) {
    if (-32..0).contains(&v) {
        out.push((v as i8) as u8);
    } else if v >= i8::MIN as i64 && v <= i8::MAX as i64 {
        out.push(0xD0);
        out.push((v as i8) as u8);
    } else if v >= i16::MIN as i64 && v <= i16::MAX as i64 {
        out.push(0xD1);
        out.extend_from_slice(&(v as i16).to_be_bytes());
    } else if v >= i32::MIN as i64 && v <= i32::MAX as i64 {
        out.push(0xD2);
        out.extend_from_slice(&(v as i32).to_be_bytes());
    } else {
        out.push(0xD3);
        out.extend_from_slice(&v.to_be_bytes());
    }
}

fn write_str(s: &str, out: &mut Vec<u8>) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 31 {
        out.push(0xA0 | (len as u8));
    } else if len <= u8::MAX as usize {
        out.push(0xD9);
        out.push(len as u8);
    } else if len <= u16::MAX as usize {
        out.push(0xDA);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xDB);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(bytes);
}

struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.pos.checked_add(n).is_none_or(|e| e > self.bytes.len()) {
            return Err(format!("truncated MessagePack at offset {}", self.pos));
        }
        let s = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn read_str(&mut self, len: usize) -> Result<String, String> {
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(String::from)
            .map_err(|_| "invalid UTF-8 in MessagePack string".to_string())
    }

    fn read_bin(&mut self, len: usize) -> Result<JsonValue, String> {
        let raw = self.take(len)?;
        // Represent UTF-8 binary blobs cleanly as strings when valid UTF-8, else byte arrays.
        match std::str::from_utf8(raw) {
            Ok(s) => Ok(JsonValue::String(s.to_string())),
            Err(_) => Ok(JsonValue::Array(
                raw.iter().map(|&b| JsonValue::Number(b as f64)).collect(),
            )),
        }
    }

    fn read_array(&mut self, len: usize, depth: usize) -> Result<JsonValue, String> {
        let mut out = Vec::with_capacity(len.min(1024));
        for _ in 0..len {
            out.push(self.read_val(depth + 1)?);
        }
        Ok(JsonValue::Array(out))
    }

    fn read_map(&mut self, len: usize, depth: usize) -> Result<JsonValue, String> {
        let mut map = BTreeMap::new();
        for _ in 0..len {
            let k_val = self.read_val(depth + 1)?;
            let key = match k_val {
                JsonValue::String(s) => s,
                JsonValue::Number(n) => format!("{n}"),
                other => other.to_json_string(),
            };
            let v = self.read_val(depth + 1)?;
            map.insert(key, v);
        }
        Ok(JsonValue::Object(map))
    }

    fn read_val(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > 64 {
            return Err("MessagePack nesting depth exceeded".to_string());
        }
        let tag = self.u8()?;
        match tag {
            0x00..=0x7F => Ok(JsonValue::Number(tag as f64)),
            0x80..=0x8F => self.read_map((tag & 0x0F) as usize, depth),
            0x90..=0x9F => self.read_array((tag & 0x0F) as usize, depth),
            0xA0..=0xBF => self.read_str((tag & 0x1F) as usize).map(JsonValue::String),
            0xC0 => Ok(JsonValue::Null),
            0xC2 => Ok(JsonValue::Bool(false)),
            0xC3 => Ok(JsonValue::Bool(true)),
            0xC4 => {
                let n = self.u8()? as usize;
                self.read_bin(n)
            }
            0xC5 => {
                let n = self.u16()? as usize;
                self.read_bin(n)
            }
            0xC6 => {
                let n = self.u32()? as usize;
                self.read_bin(n)
            }
            0xCA => {
                let f = f32::from_be_bytes(self.take(4)?.try_into().unwrap());
                Ok(JsonValue::Number(f as f64))
            }
            0xCB => {
                let f = f64::from_be_bytes(self.take(8)?.try_into().unwrap());
                Ok(JsonValue::Number(f))
            }
            0xCC => Ok(JsonValue::Number(self.u8()? as f64)),
            0xCD => Ok(JsonValue::Number(self.u16()? as f64)),
            0xCE => Ok(JsonValue::Number(self.u32()? as f64)),
            0xCF => Ok(JsonValue::Number(self.u64()? as f64)),
            0xD0 => Ok(JsonValue::Number((self.u8()? as i8) as f64)),
            0xD1 => Ok(JsonValue::Number((self.u16()? as i16) as f64)),
            0xD2 => Ok(JsonValue::Number((self.u32()? as i32) as f64)),
            0xD3 => Ok(JsonValue::Number((self.u64()? as i64) as f64)),
            0xD9 => {
                let n = self.u8()? as usize;
                self.read_str(n).map(JsonValue::String)
            }
            0xDA => {
                let n = self.u16()? as usize;
                self.read_str(n).map(JsonValue::String)
            }
            0xDB => {
                let n = self.u32()? as usize;
                self.read_str(n).map(JsonValue::String)
            }
            0xDC => {
                let n = self.u16()? as usize;
                self.read_array(n, depth)
            }
            0xDD => {
                let n = self.u32()? as usize;
                self.read_array(n, depth)
            }
            0xDE => {
                let n = self.u16()? as usize;
                self.read_map(n, depth)
            }
            0xDF => {
                let n = self.u32()? as usize;
                self.read_map(n, depth)
            }
            0xE0..=0xFF => Ok(JsonValue::Number((tag as i8) as f64)),
            other => Err(format!("unsupported MessagePack tag 0x{other:02x}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::obj;

    #[test]
    fn msgpack_roundtrips_swb_envelopes_ints_floats_and_nested_maps() {
        let sample = JsonValue::Array(vec![
            JsonValue::String("CreateSessionRequest".to_string()),
            obj([
                ("name", JsonValue::String("win-ci".to_string())),
                ("pid", JsonValue::Number(123456.0)),
                ("neg", JsonValue::Number(-42.0)),
                ("flag", JsonValue::Bool(true)),
                ("none", JsonValue::Null),
                ("ratio", JsonValue::Number(1.25)),
            ]),
        ]);
        let enc = encode_msgpack(&sample);
        // Must start with fixarray(2) = 0x92, not ASCII '{'.
        assert_eq!(enc[0], 0x92);
        let dec = decode_msgpack(&enc).expect("decode msgpack");
        assert_eq!(dec, sample);
    }
}
