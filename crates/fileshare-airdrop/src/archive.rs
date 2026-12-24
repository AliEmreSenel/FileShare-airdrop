//! The archive files travel in: a cpio (odc) inside gzip or DVZip, Apple's
//! own framing of 64 KiB pieces, each compressed or, as we send them, not.
//! Photos and videos don't shrink, and this way the length is known before
//! anything is read.

use bytes::{Bytes, BytesMut};
use flate2::{read::ZlibDecoder, write::GzDecoder};
use std::{
    fs::File,
    io::{self, Read, Write},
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

    /// Read the files and send the framed archive.
    pub async fn write(self, to: mpsc::Sender<io::Result<Bytes>>) {
        if let Err(e) = self.pieces(&to).await {
            let _ = to.send(Err(e)).await;
        }
    }

    async fn pieces(self, to: &mpsc::Sender<io::Result<Bytes>>) -> io::Result<()> {
        let mut buf = Vec::with_capacity(PIECE);
        let framed = |piece: &[u8]| {
            let len = (STORED | piece.len() as u32).to_be_bytes();
            Bytes::from([&len, piece].concat())
        };
        for (header, file) in self.parts {
            let (file, size): (Box<dyn Read + Send>, u64) = match file {
                Some((path, size)) => (Box::new(File::open(path)?), size),
                None => (Box::new(io::empty()), 0),
            };
            let len = header.len() as u64;
            let mut part = io::Cursor::new(header).chain(file.take(size));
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
                    if to.send(Ok(framed(&buf))).await.is_err() {
                        return Ok(());
                    }
                    buf.clear();
                }
            }
        }
        if !buf.is_empty() {
            let _ = to.send(Ok(framed(&buf))).await;
        }
        Ok(())
    }
}

// ---- reading ----------------------------------------------------------------

/// What's read from the network at a time: compressed, it can be a thousand
/// times as much.
const BITE: usize = 16 << 10;

/// An uploaded archive. [`Archive::next`] goes from one thing in it to the
/// next, [`Archive::data`] reads what's in a file.
pub struct Archive {
    from: mpsc::Receiver<Bytes>,
    /// Arrived, and not looked at yet.
    raw: Bytes,
    how: How,
    /// Unpacked, and not read yet.
    have: BytesMut,
    entries: usize,
    /// Of the file being read, and of the gap after it.
    left: u64,
    gap: usize,
}

enum How {
    Gzip(Box<GzDecoder<Vec<u8>>>),
    /// The start of a piece.
    DvZip(BytesMut),
}

/// One thing in the archive.
#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Dir(String),
    File(String),
}

/// The first DVZip piece in `raw`, if it's all there.
fn piece(raw: &mut BytesMut) -> io::Result<Option<BytesMut>> {
    let Some(len) = raw.first_chunk() else {
        return Ok(None);
    };
    let len = u32::from_be_bytes(*len);
    let size = (len & !STORED) as usize;
    if size == 0 || size > MAX_PIECE {
        return Err(bad("a piece of a strange size"));
    }
    if raw.len() < 4 + size {
        return Ok(None);
    }
    let piece = raw.split_to(4 + size).split_off(4);
    if len & STORED != 0 {
        return Ok(Some(piece));
    }
    let mut out = Vec::new();
    let limit = MAX_PIECE as u64 + 1;
    ZlibDecoder::new(&piece[..])
        .take(limit)
        .read_to_end(&mut out)?;
    if out.is_empty() || out.len() > MAX_PIECE {
        return Err(bad("a piece of a strange size"));
    }
    Ok(Some(out[..].into()))
}

impl Archive {
    pub fn new(from: mpsc::Receiver<Bytes>, dvzip: bool) -> Self {
        Self {
            from,
            raw: Bytes::new(),
            how: match dvzip {
                true => How::DvZip(BytesMut::new()),
                false => How::Gzip(Box::new(GzDecoder::new(Vec::new()))),
            },
            have: BytesMut::new(),
            entries: 0,
            left: 0,
            gap: 0,
        }
    }

    /// Unpack more, or fail if there's nothing more.
    async fn more(&mut self) -> io::Result<()> {
        loop {
            let new = match &mut self.how {
                How::DvZip(start) => piece(start)?.unwrap_or_default(),
                How::Gzip(gz) => BytesMut::from(&std::mem::take(gz.get_mut())[..]),
            };
            if !new.is_empty() {
                self.have.unsplit(new);
                return Ok(());
            }
            while self.raw.is_empty() {
                let next = self.from.recv().await;
                self.raw = next.ok_or(io::ErrorKind::UnexpectedEof)?;
            }
            let bite = self.raw.split_to(BITE.min(self.raw.len()));
            match &mut self.how {
                How::DvZip(start) => start.extend_from_slice(&bite),
                How::Gzip(gz) => {
                    gz.write_all(&bite)?;
                    gz.flush()?;
                }
            }
        }
    }

    async fn exactly(&mut self, n: usize) -> io::Result<BytesMut> {
        while self.have.len() < n {
            self.more().await?;
        }
        Ok(self.have.split_to(n))
    }

    /// More of the file that was last returned, until its end.
    pub async fn data(&mut self) -> io::Result<Option<Bytes>> {
        if self.left == 0 {
            return Ok(None);
        }
        if self.have.is_empty() {
            self.more().await?;
        }
        let n = self.left.min(self.have.len() as u64);
        self.left -= n;
        Ok(Some(self.have.split_to(n as usize).freeze()))
    }

    pub async fn next(&mut self) -> io::Result<Option<Entry>> {
        while self.data().await?.is_some() {}
        self.exactly(self.gap).await?;
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(bad("too many files"));
        }
        // Mode, name length and size are where they are in each format, and
        // so is how names and data are padded.
        let magic = self.exactly(6).await?;
        let (header, radix, mode, name, size, pad) = match &magic[..] {
            b"070707" => (70, 8, 12..18, 53..59, 59..70, 1),
            b"070701" => (104, 16, 8..16, 88..96, 48..56, 4),
            _ => return Err(bad("not a cpio")),
        };
        let h = self.exactly(header).await?;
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
        let gap = |len: u64| (pad - len % pad) as usize % pad as usize;
        let mut name = self.exactly(name_len as usize).await?;
        name.truncate(name.len() - 1);
        self.exactly(gap(6 + header as u64 + name_len)).await?;
        let name = String::from_utf8(name.into()).map_err(|_| bad("a name that isn't text"))?;
        if name == "TRAILER!!!" {
            return Ok(None);
        }
        (self.left, self.gap) = (size, gap(size));
        match mode & 0o170_000 {
            0o040_000 => Ok(Some(Entry::Dir(name))),
            0o100_000 => Ok(Some(Entry::File(name))),
            _ => Err(bad("something that is neither a file nor a folder")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, write::ZlibEncoder, Compression};

    async fn list(bytes: &[u8], dvzip: bool) -> io::Result<Vec<(String, Option<Vec<u8>>)>> {
        // In odd pieces, as the network has it.
        let (tx, rx) = mpsc::channel(bytes.len() / 999 + 1);
        for part in bytes.chunks(999) {
            tx.try_send(part.to_vec().into()).unwrap();
        }
        drop(tx);
        entries(Archive::new(rx, dvzip)).await
    }

    async fn entries(mut archive: Archive) -> io::Result<Vec<(String, Option<Vec<u8>>)>> {
        let mut out = Vec::new();
        while let Some(e) = archive.next().await? {
            out.push(match e {
                Entry::Dir(n) => (n, None),
                Entry::File(n) => {
                    let mut v = Vec::new();
                    while let Some(data) = archive.data().await? {
                        v.extend(data);
                    }
                    (n, Some(v))
                }
            });
        }
        Ok(out)
    }

    #[tokio::test]
    async fn archives_arrive_as_they_were_sent() {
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
        plan.write(tx).await;
        let mut framed = Vec::new();
        while let Some(b) = rx.recv().await {
            framed.extend(b.unwrap());
        }
        assert_eq!((framed.len() as u64, content), (len, 200_000));
        let want = vec![
            (".".to_string(), None),
            ("./d".into(), None),
            ("./d/big".into(), Some(big)),
            ("./empty".into(), Some(vec![])),
        ];
        assert_eq!(list(&framed, true).await.unwrap(), want);
        // Cut short anywhere, it fails.
        for at in [3, 90, 70_000, framed.len() - 1] {
            assert!(list(&framed[..at], true).await.is_err());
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
        assert_eq!(list(&zipped, true).await.unwrap(), want);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&plain).unwrap();
        assert_eq!(list(&gz.finish().unwrap(), false).await.unwrap(), want);
    }

    /// Ideally nothing anyone sends does more than fail. So for each byte of an
    /// archive set to others: reading ends, and says the same no matter how the
    /// network cuts it.
    #[tokio::test]
    async fn damage_only_makes_it_fail() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("f"), b"hello").unwrap();
        let plan = Plan::new(&[("f".to_string(), tmp.path().join("f"))]).unwrap();
        let (tx, mut rx) = mpsc::channel(9);
        plan.write(tx).await;
        let framed = rx.recv().await.unwrap().unwrap();
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&framed[4..]).unwrap();
        let mut zipped = ZlibEncoder::new(Vec::new(), Compression::fast());
        zipped.write_all(&framed[4..]).unwrap();
        let zipped = zipped.finish().unwrap();
        let zipped = [&(zipped.len() as u32).to_be_bytes(), &zipped[..]].concat();
        for (whole, dvzip) in [
            (framed.to_vec(), true),
            (zipped, true),
            (gz.finish().unwrap(), false),
        ] {
            assert_eq!(list(&whole, dvzip).await.unwrap().len(), 2);
            for at in 0..whole.len() {
                let was = whole[at];
                for new in [
                    0,
                    1,
                    0x7f,
                    0x80,
                    0xff,
                    b'0',
                    b'7',
                    b'9',
                    b'/',
                    was ^ 1,
                    was ^ 4,
                ] {
                    let mut sent = whole.clone();
                    sent[at] = new;
                    let mut read = Vec::new();
                    for cut in [sent.len(), at, at + 1, 7] {
                        let (a, b) = sent.split_at(cut);
                        let (tx, rx) = mpsc::channel(2);
                        for part in [a, b].into_iter().filter(|p| !p.is_empty()) {
                            tx.try_send(part.to_vec().into()).unwrap();
                        }
                        drop(tx);
                        read.push(entries(Archive::new(rx, dvzip)).await.ok());
                    }
                    assert!(read.iter().all(|r| *r == read[0]), "{at} {new}: {read:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn links_and_padded_newc() {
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
            list(&fine, false).await.unwrap()[0].1.as_deref(),
            Some(&b"hello"[..])
        );
        let link = gz(&[entry(0o120_777, "./abc", b"/etc/passwd"), end]);
        assert!(list(&link, false).await.is_err());
    }
}
