//! Splits a terminal output stream into whole units: runs of text and complete
//! escape sequences. Anything incomplete is held back until the rest arrives,
//! so consumers can filter sequences and draw between tokens safely.

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Token<'a> {
    /// Printable text and C0 controls.
    Text(&'a [u8]),
    /// `ESC <intermediates> <final>`.
    Esc(&'a [u8]),
    /// `ESC [ ... <final>`.
    Csi(&'a [u8]),
    /// OSC, DCS, APC, PM or SOS, including introducer and terminator.
    Str(&'a [u8]),
}

/// Longest string sequence held back before giving up and passing it through.
const MAX_HELD: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct Tokenizer {
    buf: Vec<u8>,
    /// How far an incomplete sequence at the start of `buf` was already scanned.
    scanned: usize,
}

enum Scan {
    /// Token ends at this index.
    Done(usize),
    /// Need more data; resume scanning from this index.
    More(usize),
}

impl Tokenizer {
    pub fn feed(&mut self, data: &[u8], mut f: impl FnMut(Token)) {
        self.buf.extend_from_slice(data);
        let buf = std::mem::take(&mut self.buf);
        let mut pos = 0;
        let mut resume = std::mem::take(&mut self.scanned);
        while pos < buf.len() {
            let rest = &buf[pos..];
            if rest[0] != 0x1b {
                let end = rest.iter().position(|&b| b == 0x1b).unwrap_or(rest.len());
                let whole = if end == rest.len() { end - utf8_tail(rest) } else { end };
                if whole == 0 {
                    break;
                }
                f(Token::Text(&rest[..whole]));
                pos += whole;
                continue;
            }
            if rest.len() < 2 {
                break;
            }
            let (scan, make): (Scan, fn(&[u8]) -> Token) = match rest[1] {
                b'[' => (scan_csi(rest), |b| Token::Csi(b)),
                b']' => (scan_str(rest, true, resume), |b| Token::Str(b)),
                b'P' | b'_' | b'^' | b'X' => (scan_str(rest, false, resume), |b| Token::Str(b)),
                _ => (scan_esc(rest), |b| Token::Esc(b)),
            };
            resume = 0;
            match scan {
                Scan::Done(end) => {
                    f(make(&rest[..end]));
                    pos += end;
                }
                Scan::More(_) if rest.len() > MAX_HELD => {
                    f(Token::Text(rest));
                    pos = buf.len();
                }
                Scan::More(at) => {
                    self.scanned = at;
                    break;
                }
            }
        }
        self.buf = buf[pos..].to_vec();
    }
}

/// Length of an incomplete UTF-8 character at the end of `b`.
fn utf8_tail(b: &[u8]) -> usize {
    for back in 1..=b.len().min(3) {
        let c = b[b.len() - back];
        let need = match c {
            0x80..=0xbf => continue,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => return 0,
        };
        return if back < need { back } else { 0 };
    }
    0
}

fn scan_csi(b: &[u8]) -> Scan {
    for (i, &c) in b.iter().enumerate().skip(2) {
        match c {
            0x40..=0x7e | 0x18 | 0x1a => return Scan::Done(i + 1),
            0x1b | 0x80.. => return Scan::Done(i),
            _ => {}
        }
    }
    Scan::More(0)
}

fn scan_esc(b: &[u8]) -> Scan {
    for (i, &c) in b.iter().enumerate().skip(1) {
        match c {
            0x20..=0x2f => {}
            0x1b | 0x80.. => return Scan::Done(i),
            _ => return Scan::Done(i + 1),
        }
    }
    Scan::More(0)
}

fn scan_str(b: &[u8], bel_ends: bool, resume: usize) -> Scan {
    let mut i = resume.max(2);
    while i < b.len() {
        match b[i] {
            0x07 if bel_ends => return Scan::Done(i + 1),
            0x18 | 0x1a => return Scan::Done(i + 1),
            0x1b => {
                return match b.get(i + 1) {
                    None => Scan::More(i),
                    Some(b'\\') => Scan::Done(i + 2),
                    Some(_) => Scan::Done(i),
                };
            }
            _ => i += 1,
        }
    }
    Scan::More(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(chunks: &[&[u8]]) -> Vec<(char, Vec<u8>)> {
        let mut t = Tokenizer::default();
        let mut out: Vec<(char, Vec<u8>)> = vec![];
        for c in chunks {
            t.feed(c, |tok| {
                let (k, b) = match tok {
                    Token::Text(b) => ('t', b),
                    Token::Esc(b) => ('e', b),
                    Token::Csi(b) => ('c', b),
                    Token::Str(b) => ('s', b),
                };
                match out.last_mut() {
                    Some((lk, lb)) if k == 't' && *lk == 't' => lb.extend_from_slice(b),
                    _ => out.push((k, b.to_vec())),
                }
            });
        }
        out
    }

    #[test]
    fn tokens_do_not_depend_on_chunking() {
        let s = "a\x1b[1;2mé→🦀\x1b]0;hi\x07\x1b(B\x1b]8;;x\x1b\\z\x1bP$qm\x1b\\\x1b7end".as_bytes();
        let whole = run(&[s]);
        assert_eq!(whole.len(), 10);
        for n in 1..6 {
            assert_eq!(run(&s.chunks(n).collect::<Vec<_>>()), whole, "chunk size {n}");
        }
    }

    #[test]
    fn holds_partial_utf8() {
        let mut t = Tokenizer::default();
        let mut seen = vec![];
        t.feed(&"→".as_bytes()[..2], |_| panic!("emitted a partial character"));
        t.feed(&"→".as_bytes()[2..], |k| {
            if let Token::Text(b) = k {
                seen.extend_from_slice(b)
            }
        });
        assert_eq!(seen, "→".as_bytes());
    }
}
