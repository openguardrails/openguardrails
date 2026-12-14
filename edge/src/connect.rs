//! Connect streaming framing (`application/connect+proto`): each message is a
//! flags byte, a big-endian u32 length and the payload. Flag 0x01 marks a
//! gzip-compressed payload, 0x02 the end-of-stream message, whose payload is
//! JSON (`{}` or `{"error": {...}}`).

use std::io::{Read as _, Write as _};

use anyhow::{Context, bail};
use bytes::{Buf as _, Bytes, BytesMut};

const COMPRESSED: u8 = 0x01;
const END: u8 = 0x02;
/// Larger messages are refused rather than buffered.
pub const MAX_MESSAGE: usize = 64 << 20;

#[derive(Debug, PartialEq)]
pub enum Frame {
    Message(Vec<u8>),
    /// The end-of-stream JSON.
    End(Vec<u8>),
}

/// Splits a byte stream into frames, inflating compressed ones.
#[derive(Default)]
pub struct Decoder {
    buf: BytesMut,
}

impl Decoder {
    pub fn push(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// The next complete frame, if one has arrived.
    pub fn next(&mut self) -> anyhow::Result<Option<Frame>> {
        if self.buf.len() < 5 {
            return Ok(None);
        }
        let flags = self.buf[0];
        let n = u32::from_be_bytes(self.buf[1..5].try_into()?) as usize;
        if n > MAX_MESSAGE {
            bail!("message of {n} bytes is too large");
        }
        if self.buf.len() < 5 + n {
            return Ok(None);
        }
        self.buf.advance(5);
        let payload = self.buf.split_to(n);
        let payload = if flags & COMPRESSED != 0 {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&payload[..])
                .take(MAX_MESSAGE as u64 + 1)
                .read_to_end(&mut out)
                .context("gzip")?;
            if out.len() > MAX_MESSAGE {
                bail!("message inflates past {MAX_MESSAGE} bytes");
            }
            out
        } else {
            payload.to_vec()
        };
        Ok(Some(if flags & END != 0 {
            Frame::End(payload)
        } else {
            Frame::Message(payload)
        }))
    }

    /// Bytes of an incomplete frame left over.
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

fn frame(flags: u8, payload: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out.into()
}

/// One message, gzip-compressed when `gzip` (the peer accepts it).
pub fn message(payload: &[u8], gzip: bool) -> Bytes {
    if gzip {
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        if z.write_all(payload).is_ok()
            && let Ok(c) = z.finish()
        {
            return frame(COMPRESSED, &c);
        }
    }
    frame(0, payload)
}

/// The end of the stream: success, or a Connect error (`code` is a Connect
/// code name such as `"permission_denied"`).
pub fn end(error: Option<(&str, &str)>) -> Bytes {
    let body = match error {
        None => serde_json::json!({}),
        Some((code, msg)) => serde_json::json!({ "error": { "code": code, "message": msg } }),
    };
    frame(END, body.to_string().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_anywhere_come_out_whole() {
        let mut wire = Vec::new();
        wire.extend_from_slice(&message(b"first", false));
        wire.extend_from_slice(&message(&[7u8; 300], true));
        wire.extend_from_slice(&end(Some(("permission_denied", "blocked"))));
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for chunk in wire.chunks(3) {
            d.push(chunk);
            while let Some(f) = d.next().unwrap() {
                got.push(f);
            }
        }
        assert_eq!(d.pending(), 0);
        assert_eq!(got[0], Frame::Message(b"first".to_vec()));
        assert_eq!(got[1], Frame::Message(vec![7u8; 300]));
        let Frame::End(j) = &got[2] else { panic!() };
        let j: serde_json::Value = serde_json::from_slice(j).unwrap();
        assert_eq!(j["error"]["code"], "permission_denied");
    }

    #[test]
    fn oversized_frames_are_refused() {
        let mut d = Decoder::default();
        let mut h = vec![0u8];
        h.extend_from_slice(&((MAX_MESSAGE as u32) + 1).to_be_bytes());
        d.push(&h);
        assert!(d.next().is_err());
    }
}
