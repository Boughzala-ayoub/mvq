//! One encoding for sockets, state files and cache entries: u32 BE count, then (u32 BE length, bytes) each.
use std::io::{self, Read, Write};

const MAX: u32 = 1 << 30;

pub fn encode<T: AsRef<[u8]>>(items: &[T]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + items.iter().map(|i| 4 + i.as_ref().len()).sum::<usize>());
    b.extend((items.len() as u32).to_be_bytes());
    for i in items {
        b.extend((i.as_ref().len() as u32).to_be_bytes());
        b.extend(i.as_ref());
    }
    b
}

pub fn send<T: AsRef<[u8]>>(w: &mut impl Write, items: &[T]) -> io::Result<()> {
    w.write_all(&encode(items))?;
    w.flush()
}

/// Ok(None) on a clean end of stream before a message starts.
pub fn recv_bytes(r: &mut impl Read) -> io::Result<Option<Vec<Vec<u8>>>> {
    let mut n = [0u8; 4];
    match r.read(&mut n)? {
        0 => return Ok(None),
        k => r.read_exact(&mut n[k..])?,
    }
    let mut out = Vec::new();
    for _ in 0..u32::from_be_bytes(n) {
        let mut l = [0u8; 4];
        r.read_exact(&mut l)?;
        let l = u32::from_be_bytes(l);
        if l > MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
        }
        let mut v = Vec::new();
        if r.take(l as u64).read_to_end(&mut v)? != l as usize {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        out.push(v);
    }
    Ok(Some(out))
}

pub fn recv(r: &mut impl Read) -> io::Result<Option<Vec<String>>> {
    let Some(m) = recv_bytes(r)? else { return Ok(None) };
    let bad = |_| io::Error::new(io::ErrorKind::InvalidData, "not UTF-8");
    m.into_iter().map(|v| String::from_utf8(v).map_err(bad)).collect::<io::Result<_>>().map(Some)
}

/// Decode a file written with `encode`. Anything unexpected is None: callers treat it as "no record".
pub fn decode_file(path: &std::path::Path) -> Option<Vec<Vec<u8>>> {
    let bytes = std::fs::read(path).ok()?;
    let mut r = &bytes[..];
    let m = recv_bytes(&mut r).ok()??;
    r.is_empty().then_some(m)
}
