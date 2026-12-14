//! Just enough of the protobuf wire format to read and write the handful of
//! Cursor messages Edge answers, without generated code. Fields Edge does not
//! know are skipped on read and never invented on write.

use anyhow::{Context, bail};

/// One field as it appears on the wire.
#[derive(Debug, Clone, PartialEq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32(u32),
}

impl<'a> Value<'a> {
    pub fn bytes(&self) -> Option<&'a [u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn str(&self) -> Option<&'a str> {
        self.bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn varint(&self) -> Option<u64> {
        match self {
            Value::Varint(v) => Some(*v),
            _ => None,
        }
    }
}

fn varint(b: &[u8], i: &mut usize) -> anyhow::Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let c = *b.get(*i).context("truncated varint")?;
        *i += 1;
        v |= u64::from(c & 0x7f) << shift;
        if c < 0x80 {
            return Ok(v);
        }
    }
    bail!("varint too long")
}

/// The fields of a message, in wire order.
pub fn fields(b: &[u8]) -> anyhow::Result<Vec<(u32, Value<'_>)>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let key = varint(b, &mut i)?;
        let no = u32::try_from(key >> 3).context("field number")?;
        if no == 0 {
            bail!("field number 0");
        }
        let v = match key & 7 {
            0 => Value::Varint(varint(b, &mut i)?),
            1 => {
                let s = b.get(i..i + 8).context("truncated fixed64")?;
                i += 8;
                Value::Fixed64(u64::from_le_bytes(s.try_into()?))
            }
            2 => {
                let n = usize::try_from(varint(b, &mut i)?)?;
                let s = b
                    .get(i..i.checked_add(n).context("length")?)
                    .context("truncated bytes")?;
                i += n;
                Value::Bytes(s)
            }
            5 => {
                let s = b.get(i..i + 4).context("truncated fixed32")?;
                i += 4;
                Value::Fixed32(u32::from_le_bytes(s.try_into()?))
            }
            t => bail!("wire type {t}"),
        };
        out.push((no, v));
    }
    Ok(out)
}

/// The last occurrence of field `no` (proto3 semantics for singular fields).
pub fn get<'a>(fs: &[(u32, Value<'a>)], no: u32) -> Option<Value<'a>> {
    fs.iter()
        .rev()
        .find(|(n, _)| *n == no)
        .map(|(_, v)| v.clone())
}

/// Every occurrence of field `no` (repeated fields).
pub fn all<'a>(fs: &'a [(u32, Value<'a>)], no: u32) -> impl Iterator<Item = &'a Value<'a>> {
    fs.iter().filter(move |(n, _)| *n == no).map(|(_, v)| v)
}

/// A message being written.
#[derive(Default, Debug, Clone)]
pub struct Msg(Vec<u8>);

impl Msg {
    pub fn new() -> Self {
        Self::default()
    }

    fn put_varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn key(&mut self, no: u32, wire: u64) {
        self.put_varint((u64::from(no) << 3) | wire);
    }

    pub fn varint(mut self, no: u32, v: u64) -> Self {
        self.key(no, 0);
        self.put_varint(v);
        self
    }

    pub fn double(mut self, no: u32, v: f64) -> Self {
        self.key(no, 1);
        self.0.extend_from_slice(&v.to_bits().to_le_bytes());
        self
    }

    pub fn bool(self, no: u32, v: bool) -> Self {
        self.varint(no, u64::from(v))
    }

    pub fn bytes(mut self, no: u32, b: &[u8]) -> Self {
        self.key(no, 2);
        self.put_varint(b.len() as u64);
        self.0.extend_from_slice(b);
        self
    }

    pub fn str(self, no: u32, s: &str) -> Self {
        self.bytes(no, s.as_bytes())
    }

    pub fn msg(self, no: u32, m: Msg) -> Self {
        self.bytes(no, &m.0)
    }

    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let inner = Msg::new().str(1, "hello").varint(2, 300);
        let b = Msg::new()
            .msg(4, inner)
            .bool(7, true)
            .str(4, "again")
            .finish();
        let fs = fields(&b).unwrap();
        let first = all(&fs, 4).next().unwrap().bytes().unwrap();
        let f2 = fields(first).unwrap();
        assert_eq!(get(&f2, 1).unwrap().str(), Some("hello"));
        assert_eq!(get(&f2, 2).unwrap().varint(), Some(300));
        assert_eq!(get(&fs, 4).unwrap().str(), Some("again"));
        assert_eq!(get(&fs, 7).unwrap().varint(), Some(1));
        assert_eq!(get(&fs, 9), None);
    }

    #[test]
    fn malformed_input_is_an_error_not_a_panic() {
        for bad in [
            &[0x0a, 0x05, b'a'][..],
            &[0x80][..],
            &[0x0b][..],
            &[0x00][..],
        ] {
            assert!(fields(bad).is_err(), "{bad:?}");
        }
        // A 32-bit field and a 64-bit field.
        let ok = [0x0d, 1, 0, 0, 0, 0x11, 1, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            fields(&ok).unwrap(),
            vec![(1, Value::Fixed32(1)), (2, Value::Fixed64(1))]
        );
    }
}
