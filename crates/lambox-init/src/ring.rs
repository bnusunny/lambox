//! A bounded byte buffer addressed by absolute offsets: the output of one exec channel
//! (protocol draft, section 6). Offsets count bytes since the exec started. When the buffer
//! is full the oldest bytes are dropped, and a reader asking for them is told about the gap
//! instead of silently getting later bytes.

use std::collections::VecDeque;

#[derive(Debug)]
pub struct Ring {
    buf: VecDeque<u8>,
    /// Offset of `buf[0]`.
    start: u64,
    cap: usize,
}

/// What a read returned.
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    /// Set when the requested offset was already dropped: bytes `[from, to)` are lost.
    pub gap: Option<(u64, u64)>,
    /// Offset of the first byte of `data`.
    pub offset: u64,
    pub data: Vec<u8>,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            start: 0,
            cap: cap.max(1),
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.len() >= self.cap {
            // Only the tail fits.
            let skip = data.len() - self.cap;
            self.start += (self.buf.len() + skip) as u64;
            self.buf.clear();
            self.buf.extend(&data[skip..]);
            return;
        }
        let overflow = (self.buf.len() + data.len()).saturating_sub(self.cap);
        if overflow > 0 {
            self.buf.drain(..overflow);
            self.start += overflow as u64;
        }
        self.buf.extend(data);
    }

    /// Total bytes ever written.
    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    /// Whether any byte has been dropped.
    pub fn truncated(&self) -> bool {
        self.start > 0
    }

    /// Up to `max` bytes from `offset`. An offset past the end returns nothing.
    pub fn read(&self, offset: u64, max: usize) -> Chunk {
        let (gap, from) = if offset < self.start {
            (Some((offset, self.start)), self.start)
        } else {
            (None, offset.min(self.end()))
        };
        let skip = (from - self.start) as usize;
        let data = self.buf.iter().skip(skip).take(max).copied().collect();
        Chunk {
            gap,
            offset: from,
            data,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_follow_offsets() {
        let mut r = Ring::new(16);
        r.push(b"hello ");
        r.push(b"world");
        assert_eq!(r.end(), 11);
        assert_eq!(
            r.read(0, 100),
            Chunk {
                gap: None,
                offset: 0,
                data: b"hello world".to_vec()
            }
        );
        assert_eq!(r.read(6, 3).data, b"wor");
        assert!(r.read(11, 100).data.is_empty());
        assert!(r.read(50, 100).data.is_empty());
        assert!(!r.truncated());
    }

    #[test]
    fn dropped_bytes_are_reported_as_a_gap() {
        let mut r = Ring::new(4);
        r.push(b"abcdef");
        assert_eq!(r.end(), 6);
        assert!(r.truncated());
        assert_eq!(
            r.read(0, 100),
            Chunk {
                gap: Some((0, 2)),
                offset: 2,
                data: b"cdef".to_vec()
            }
        );
        r.push(b"gh");
        assert_eq!(
            r.read(3, 100),
            Chunk {
                gap: Some((3, 4)),
                offset: 4,
                data: b"efgh".to_vec()
            }
        );
        assert_eq!(
            r.read(5, 100),
            Chunk {
                gap: None,
                offset: 5,
                data: b"fgh".to_vec()
            }
        );
    }

    #[test]
    fn a_write_larger_than_the_ring_keeps_its_tail() {
        let mut r = Ring::new(3);
        r.push(b"x");
        r.push(b"123456");
        assert_eq!(r.end(), 7);
        assert_eq!(r.read(4, 10).data, b"456");
    }
}
