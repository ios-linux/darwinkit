//! Share: the WebSocket protocol (RFC 6455) on a std TcpStream: the handshake's accept key, reading a client's
//! (masked) frames and writing the server's (unmasked) ones. Fragmented messages are joined; a message is capped.
use std::io::{Read, Write};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_MESSAGE: usize = 1 << 20;

pub fn accept_key(client_key: &str) -> String {
    let mut h = sha1_smol::Sha1::new();
    h.update(client_key.trim().as_bytes());
    h.update(GUID.as_bytes());
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(h.digest().bytes())
}

pub enum Msg {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

/// Reads one message. Err on a broken connection or a protocol error (a timeout surfaces as io::ErrorKind::WouldBlock /
/// TimedOut only between messages: a frame begun is read to its end).
pub fn read(s: &mut impl Read) -> std::io::Result<Msg> {
    let mut data = Vec::new();
    let mut first_op = None;
    loop {
        let mut h = [0u8; 2];
        if first_op.is_none() {
            s.read_exact(&mut h[..1])?;
            read_full(s, &mut h[1..])?;
        } else {
            read_full(s, &mut h)?;
        }
        let fin = h[0] & 0x80 != 0;
        let rsv = h[0] & 0x70;
        let op = h[0] & 0x0f;
        let bad = |m: &str| Err(std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string()));
        // RFC 6455: no negotiated extensions -> RSV bits must be 0; client frames must be masked;
        // only defined opcodes; control frames (op >= 8) must not be fragmented.
        if rsv != 0 {
            return bad("non-zero reserved bits");
        }
        if h[1] & 0x80 == 0 {
            return bad("unmasked client frame");
        }
        if !matches!(op, 0 | 1 | 2 | 8 | 9 | 0xa) {
            return bad("reserved opcode");
        }
        if op >= 8 && !fin {
            return bad("fragmented control frame");
        }
        if (op == 0 && first_op.is_none()) || (matches!(op, 1 | 2) && first_op.is_some()) {
            return bad("bad fragment sequence");
        }
        let mut len = (h[1] & 0x7f) as u64;
        if len == 126 {
            let mut b = [0u8; 2];
            read_full(s, &mut b)?;
            len = u16::from_be_bytes(b) as u64;
        } else if len == 127 {
            let mut b = [0u8; 8];
            read_full(s, &mut b)?;
            len = u64::from_be_bytes(b);
            if len & (1u64 << 63) != 0 {
                return bad("invalid 64-bit length");
            }
        }
        if op >= 8 && len > 125 {
            return bad("control frame payload > 125");
        }
        if len > MAX_MESSAGE as u64 || data.len().saturating_add(len as usize) > MAX_MESSAGE {
            return bad("message too large");
        }
        let mut mask = [0u8; 4];
        read_full(s, &mut mask)?;
        let mut p = vec![0u8; len as usize];
        read_full(s, &mut p)?;
        for (i, b) in p.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        match op {
            0x8 => return Ok(Msg::Close),
            0x9 => return Ok(Msg::Ping(p)),
            0xa => return Ok(Msg::Pong),
            _ => {}
        }
        if op != 0 {
            first_op = Some(op);
        }
        data.extend_from_slice(&p);
        if fin {
            return Ok(match first_op {
                Some(1) => Msg::Text(String::from_utf8_lossy(&data).into_owned()),
                _ => Msg::Binary(data),
            });
        }
    }
}

/// read_exact that keeps going through read timeouts (the socket's timeout is for idle checks between messages)
fn read_full(s: &mut impl Read, mut b: &mut [u8]) -> std::io::Result<()> {
    let mut tries = 0;
    while !b.is_empty() {
        match s.read(b) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                tries = 0;
                b = &mut b[n..];
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {
                tries += 1;
                if tries > 30 {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn write(s: &mut impl Write, op: u8, payload: &[u8]) -> std::io::Result<()> {
    // Write the 2-10 byte RFC 6455 header + payload via `write_vectored` (zero heap alloc / zero
    // payload copy while keeping header + body coalesced into a single TCP write).
    use std::io::IoSlice;
    let n = payload.len();
    let mut hdr = [0u8; 10];
    hdr[0] = 0x80 | op;
    let hlen = if n < 126 {
        hdr[1] = n as u8;
        2
    } else if n < 65536 {
        hdr[1] = 126;
        hdr[2..4].copy_from_slice(&(n as u16).to_be_bytes());
        4
    } else {
        hdr[1] = 127;
        hdr[2..10].copy_from_slice(&(n as u64).to_be_bytes());
        10
    };
    if payload.is_empty() {
        return s.write_all(&hdr[..hlen]);
    }
    let mut slices = [IoSlice::new(&hdr[..hlen]), IoSlice::new(payload)];
    let mut pending = &mut slices[..];
    while !pending.is_empty() {
        match s.write_vectored(pending) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(w) => IoSlice::advance_slices(&mut pending, w),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_accept_key() {
        // RFC 6455 section 1.3's example
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn masked_and_fragmented() {
        // "Hel" + "lo" as a masked text frame and a continuation (RFC 6455 5.7)
        let mut wire = vec![0x01, 0x83, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d];
        wire.extend_from_slice(&[0x80, 0x82, 0x37, 0xfa, 0x21, 0x3d, 0x5b, 0x95]);
        match read(&mut std::io::Cursor::new(wire)).unwrap() {
            Msg::Text(t) => assert_eq!(t, "Hello"),
            _ => panic!(),
        }
        // unmasked, reserved opcode, a continuation with nothing open: refused
        for w in [vec![0x81u8, 0x01, b'x'], vec![0x83, 0x80, 0, 0, 0, 0], vec![0x80, 0x80, 0, 0, 0, 0]] {
            assert!(read(&mut std::io::Cursor::new(w)).is_err());
        }
        let mut out = vec![];
        write(&mut out, 2, &vec![7u8; 300]).unwrap();
        assert_eq!(&out[..4], &[0x82, 126, 1, 44]);
    }
}
