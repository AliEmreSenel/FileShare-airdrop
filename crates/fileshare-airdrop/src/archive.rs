//! The archive files travel in: a cpio (odc) inside gzip or DVZip, Apple's
//! own framing of 64 KiB pieces, each compressed or, as we send them, not.
//! Photos and videos don't shrink, and this way the length is known before
//! anything is read.

use bytes::Bytes;
use flate2::read::{GzDecoder, ZlibDecoder};
use std::{
    fs::File,
    io::{self, Cursor, Read},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use tokio::sync::mpsc;

const PIECE: usize = 64 << 10;
/// Set in a piece's length when it isn't compressed.
const STORED: u32 = 0x8000_0000;
/// The largest piece taken. Apple's are 64 KiB.
const MAX_PIECE: usize = 4 << 20;
/// Eleven octal digits.
const MAX_FILE: u64 = (1 << 33) - 1;
const MAX_ENTRIES: usize = 100_000;
const DIR: u32 = 0o040_755;
const FILE: u32 = 0o100_644;

fn bad(why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("a damaged archive: {why}"),
    )
}

// ---- writing ----------------------------------------------------------------

/// What is about to be sent, with every length known.
pub struct Plan {
    /// Headers, and the files that follow them.
    parts: Vec<(Vec<u8>, Option<(PathBuf, u64)>)>,
    /// Of the archive, before it's framed.
    len: u64,
}

impl Plan {
    /// `items` are files and folders, by the name they arrive under.
    pub fn new(items: &[(String, PathBuf)]) -> io::Result<Plan> {
        let mut plan = Plan {
            parts: Vec::new(),
            len: 0,
        };
        plan.entry(".", DIR, None, 0);
        for (name, path) in items {
            plan.add(&format!("./{name}"), path)?;
        }
        plan.entry("TRAILER!!!", 0, None, 0);
        Ok(plan)
    }

    fn add(&mut self, name: &str, path: &Path) -> io::Result<()> {
        let meta = std::fs::metadata(path)?;
        let modified = meta.modified().ok();
        let mtime = modified.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        let mtime = mtime.map_or(0, |d| d.as_secs());
        if meta.is_file() {
            if meta.len() > MAX_FILE {
                let e = format!("{}: AirDrop takes files up to 8 GB", path.display());
                return Err(io::Error::other(e));
            }
            self.entry(name, FILE, Some((path.into(), meta.len())), mtime);
        } else if meta.is_dir() {
            self.entry(name, DIR, None, mtime);
            let mut inside = std::fs::read_dir(path)?.collect::<io::Result<Vec<_>>>()?;
            inside.sort_by_key(|e| e.file_name());
            for e in inside {
                let kind = e.file_type()?;
                // Links could lead anywhere, or in circles.
                if kind.is_file() || kind.is_dir() {
                    let file = e.file_name();
                    let file = file.to_str().ok_or_else(|| {
                        io::Error::other(format!(
                            "{}: not a name an iPhone takes",
                            e.path().display()
                        ))
                    })?;
                    self.add(&format!("{name}/{file}"), &e.path())?;
                }
            }
        }
        Ok(())
    }

    fn entry(&mut self, name: &str, mode: u32, file: Option<(PathBuf, u64)>, mtime: u64) {
        let size = file.as_ref().map_or(0, |f| f.1);
        let ino = self.parts.len() + 1;
        // Magic, device, inode, mode, uid, gid, links, rdev, mtime, name
        // length with its NUL, size.
        let header = format!(
            "070707{:06o}{:06o}{mode:06o}{:06o}{:06o}{:06o}{:06o}{:011o}{:06o}{size:011o}{name}\0",
            0,
            ino & 0o777_777,
            501,
            20,
            1,
            0,
            mtime & MAX_FILE,
            name.len() + 1,
        );
        self.len += header.len() as u64 + size;
        self.parts.push((header.into_bytes(), file));
    }

    /// Bytes of files in it.
    pub fn content(&self) -> u64 {
        self.parts
            .iter()
            .filter_map(|(_, f)| f.as_ref())
            .map(|f| f.1)
            .sum()
    }

    /// Of what [`Plan::write`] sends.
    pub fn framed_len(&self) -> u64 {
        self.len + 4 * self.len.div_ceil(PIECE as u64)
    }

    /// Read the files and send the framed archive. Blocking.
    pub fn write(self, to: mpsc::Sender<io::Result<Bytes>>) {
        let result = self.pieces(|piece| {
            let mut framed = Vec::with_capacity(4 + piece.len());
            framed.extend((STORED | piece.len() as u32).to_be_bytes());
            framed.extend(piece);
            to.blocking_send(Ok(framed.into())).is_ok()
        });
        if let Err(e) = result {
            let _ = to.blocking_send(Err(e));
        }
    }

    fn pieces(self, mut send: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
        let mut buf = Vec::with_capacity(PIECE);
        for (header, file) in self.parts {
            let (file, size): (Box<dyn Read>, u64) = match file {
                Some((path, size)) => (Box::new(File::open(path)?), size),
                None => (Box::new(io::empty()), 0),
            };
            let len = header.len() as u64;
            let mut part = Cursor::new(header).chain(file.take(size));
            let mut left = len + size;
            while left > 0 {
                let room = (PIECE - buf.len()) as u64;
                let n = part.by_ref().take(room).read_to_end(&mut buf)? as u64;
                if n == 0 {
                    return Err(io::Error::other(
                        "a file got shorter while it was being sent",
                    ));
                }
                left -= n;
                if buf.len() == PIECE {
                    if !send(&buf) {
                        return Ok(());
                    }
                    buf.clear();
                }
            }
        }
        if !buf.is_empty() {
            send(&buf);
        }
        Ok(())
    }
}

// ---- reading ----------------------------------------------------------------

/// Bytes from the network, for blocking code.
pub struct Incoming {
    from: mpsc::Receiver<Bytes>,
    now: Bytes,
}

impl Incoming {
    pub fn new(from: mpsc::Receiver<Bytes>) -> Self {
        let now = Bytes::new();
        Self { from, now }
    }
}

impl Read for Incoming {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.now.is_empty() {
            match self.from.blocking_recv() {
                Some(b) => self.now = b,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.now.len());
        buf[..n].copy_from_slice(&self.now.split_to(n));
        Ok(n)
    }
}

struct DvZip<R> {
    from: R,
    piece: Cursor<Vec<u8>>,
}

impl<R: Read> Read for DvZip<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.piece.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            let mut len = [0; 4];
            self.from.read_exact(&mut len)?;
            let len = u32::from_be_bytes(len);
            let size = (len & !STORED) as usize;
            if size == 0 || size > MAX_PIECE {
                return Err(bad("a piece of a strange size"));
            }
            let mut raw = Vec::new();
            self.from.by_ref().take(size as u64).read_to_end(&mut raw)?;
            if raw.len() < size {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if len & STORED == 0 {
                let mut out = Vec::new();
                let limit = MAX_PIECE as u64 + 1;
                ZlibDecoder::new(&raw[..])
                    .take(limit)
                    .read_to_end(&mut out)?;
                if out.is_empty() || out.len() > MAX_PIECE {
                    return Err(bad("a piece of a strange size"));
                }
                raw = out;
            }
            self.piece = Cursor::new(raw);
        }
    }
}

/// One thing in the archive.
pub enum Entry<'a> {
    Dir(&'a str),
    File(&'a str, &'a mut dyn Read),
}

/// Read an uploaded archive to its end, handing over each entry. Blocking.
pub fn read(
    from: impl Read,
    dvzip: bool,
    mut each: impl FnMut(Entry) -> io::Result<()>,
) -> io::Result<()> {
    let mut from: Box<dyn Read> = if dvzip {
        let piece = Cursor::default();
        Box::new(DvZip { from, piece })
    } else {
        Box::new(GzDecoder::new(from))
    };
    for _ in 0..MAX_ENTRIES {
        let mut magic = [0; 6];
        from.read_exact(&mut magic)?;
        // Mode, name length and size are where they are in each format, and
        // so is how names and data are padded.
        let (header, radix, mode, name, size, pad) = match &magic {
            b"070707" => (70, 8, 12..18, 53..59, 59..70, 1),
            b"070701" => (104, 16, 8..16, 88..96, 48..56, 4),
            _ => return Err(bad("not a cpio")),
        };
        let mut h = vec![0; header];
        from.read_exact(&mut h)?;
        let number = |r: std::ops::Range<usize>| {
            let digits = std::str::from_utf8(&h[r]).ok();
            digits
                .and_then(|d| u64::from_str_radix(d, radix).ok())
                .ok_or_else(|| bad("a header"))
        };
        let (mode, name_len, size) = (number(mode)?, number(name)?, number(size)?);
        if name_len == 0 || name_len > 4096 {
            return Err(bad("a name of a strange length"));
        }
        let mut name = vec![0; name_len as usize];
        from.read_exact(&mut name)?;
        let skip = |from: &mut dyn Read, len: u64| {
            let gap = (pad - len % pad) % pad;
            io::copy(&mut from.take(gap), &mut io::sink()).map(drop)
        };
        skip(&mut from, 6 + header as u64 + name_len)?;
        name.pop();
        let name = String::from_utf8(name).map_err(|_| bad("a name that isn't text"))?;
        if name == "TRAILER!!!" {
            return Ok(());
        }
        let mut data = from.by_ref().take(size);
        match mode & 0o170_000 {
            0o040_000 => each(Entry::Dir(&name))?,
            0o100_000 => each(Entry::File(&name, &mut data))?,
            _ => return Err(bad("something that is neither a file nor a folder")),
        }
        // Whatever wasn't wanted; the archive may also have ended early.
        io::copy(&mut data, &mut io::sink())?;
        if data.limit() > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        skip(&mut from, size)?;
    }
    Err(bad("too many files"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, write::ZlibEncoder, Compression};
    use std::io::Write;

    fn list(bytes: &[u8], dvzip: bool) -> io::Result<Vec<(String, Option<Vec<u8>>)>> {
        let mut out = Vec::new();
        read(bytes, dvzip, |e| {
            out.push(match e {
                Entry::Dir(n) => (n.into(), None),
                Entry::File(n, data) => {
                    let mut v = Vec::new();
                    data.read_to_end(&mut v)?;
                    (n.into(), Some(v))
                }
            });
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn archives_arrive_as_they_were_sent() {
        let tmp = tempfile::tempdir().unwrap();
        let big: Vec<u8> = (0..200_000u32).map(|i| (i ^ (i >> 5)) as u8).collect();
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        std::fs::write(tmp.path().join("d/big"), &big).unwrap();
        std::fs::write(tmp.path().join("empty"), b"").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tmp.path().join("d/link")).unwrap();
        let items = ["d", "empty"].map(|n| (n.to_string(), tmp.path().join(n)));
        let plan = Plan::new(&items).unwrap();
        let (len, content) = (plan.framed_len(), plan.content());
        let (tx, mut rx) = mpsc::channel(100);
        plan.write(tx);
        let mut framed = Vec::new();
        while let Some(b) = rx.blocking_recv() {
            framed.extend(b.unwrap());
        }
        assert_eq!((framed.len() as u64, content), (len, 200_000));
        let want = vec![
            (".".to_string(), None),
            ("./d".into(), None),
            ("./d/big".into(), Some(big)),
            ("./empty".into(), Some(vec![])),
        ];
        assert_eq!(list(&framed, true).unwrap(), want);
        // Cut short anywhere, it fails.
        for at in [3, 90, 70_000, framed.len() - 1] {
            assert!(list(&framed[..at], true).is_err());
        }

        // The other forms Apple's devices send: compressed pieces, gzip.
        let mut plain = Vec::new();
        for piece in framed.chunks(PIECE + 4) {
            plain.extend(&piece[4..]);
        }
        let mut zipped = Vec::new();
        for piece in plain.chunks(PIECE) {
            let mut z = ZlibEncoder::new(Vec::new(), Compression::fast());
            z.write_all(piece).unwrap();
            let z = z.finish().unwrap();
            zipped.extend((z.len() as u32).to_be_bytes());
            zipped.extend(z);
        }
        assert_eq!(list(&zipped, true).unwrap(), want);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&plain).unwrap();
        assert_eq!(list(&gz.finish().unwrap(), false).unwrap(), want);
    }

    #[test]
    fn links_and_padded_newc() {
        let entry = |mode: u32, name: &str, data: &[u8]| {
            let mut e = format!(
                "070701{:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{name}\0",
                1, 0, 0, 1, 0, data.len(), 0, 0, 0, 0, name.len() + 1, 0
            )
            .into_bytes();
            e.resize(e.len().next_multiple_of(4), 0);
            e.extend(data);
            e.resize(e.len().next_multiple_of(4), 0);
            e
        };
        let gz = |entries: &[Vec<u8>]| {
            let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
            gz.write_all(&entries.concat()).unwrap();
            gz.finish().unwrap()
        };
        let end = entry(0, "TRAILER!!!", b"");
        let fine = gz(&[
            entry(FILE, "./abc", b"hello"),
            entry(FILE, "./x", b""),
            end.clone(),
        ]);
        assert_eq!(
            list(&fine, false).unwrap()[0].1.as_deref(),
            Some(&b"hello"[..])
        );
        let link = gz(&[entry(0o120_777, "./abc", b"/etc/passwd"), end]);
        assert!(list(&link, false).is_err());
    }
}
