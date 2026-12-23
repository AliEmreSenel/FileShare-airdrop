//! Taking files: one TLS connection from a sender, its offer shown like any
//! other, and what it uploads staged next to where it goes.

use crate::{
    archive::{self, Entry},
    messages::{decode, encode, Answer, Ask, Discovered, MAX_BODY, MODEL},
    AirDrop,
};
use bytes::Bytes;
use fileshare_core::{
    engine::{unique_path, Event, FileSummary},
    manifest::TransferId,
    store::Status,
};
use fileshare_ipc::{
    ledger::{cancelled, file},
    Decision,
};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::Incoming,
    header::{CONNECTION, CONTENT_TYPE},
    server::conn::http1::Builder,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    convert::Infallible,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{mpsc, watch},
    time::timeout,
};

/// How long an offer waits for the user. iPhones give up after about 45 s.
const ANSWER_WITHIN: Duration = Duration::from_secs(40);
/// A connection that says nothing for this long is closed.
const IDLE: Duration = Duration::from_secs(60);
/// More than was offered, for what a sender adds or converts on the way.
const MARGIN: u64 = 64 << 20;

/// One connection's transfer. There's never a second one.
#[derive(Default)]
struct Conversation {
    transfer: Option<TransferId>,
    accepted: Option<Accepted>,
    /// Why it broke off.
    error: Option<String>,
}

struct Accepted {
    dir: PathBuf,
    stop: watch::Receiver<bool>,
    items: Vec<Item>,
}

/// One of the offered files or folders.
#[derive(Clone, Debug)]
struct Item {
    name: String,
    size: u64,
    directory: bool,
    /// Its path in the archive, without the `./`.
    path: String,
}

fn answer(status: StatusCode, body: Vec<u8>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if status == StatusCode::OK {
        headers.insert(CONTENT_TYPE, "application/octet-stream".parse().unwrap());
    } else {
        headers.insert(CONNECTION, "close".parse().unwrap());
    }
    response
}

impl AirDrop {
    /// Serve one connection to its end.
    pub(crate) async fn serve(&self, tls: impl AsyncRead + AsyncWrite + Unpin) {
        let state = Mutex::new(Conversation::default());
        let service = service_fn(|request| async {
            Ok::<_, Infallible>(self.handle(request, &state).await.unwrap_or_else(|e| {
                tracing::debug!(error = %e, "AirDrop request");
                state.lock().unwrap().error = Some(e.to_string());
                answer(StatusCode::BAD_REQUEST, Vec::new())
            }))
        });
        let mut http = Builder::new();
        http.timer(TokioTimer::new()).header_read_timeout(IDLE);
        let ended = http.serve_connection(TokioIo::new(tls), service).await;
        // Whatever ended it early, an unfinished transfer has failed.
        let state = state.into_inner().unwrap();
        let Some(id) = state.transfer else { return };
        let status = match self.ledger.get(id).map(|s| s.status) {
            Ok(Status::AwaitingDecision) => Status::Cancelled {
                by_local: false,
                reason: "The sender stopped waiting".into(),
            },
            Ok(Status::Active) => {
                tracing::debug!(?ended, "AirDrop connection ended early");
                let reason = state.error;
                Status::Failed {
                    reason: reason
                        .unwrap_or_else(|| "The sender stopped before everything arrived".into()),
                }
            }
            _ => return,
        };
        self.ledger.finish(id, status);
    }

    async fn handle(
        &self,
        request: Request<Incoming>,
        state: &Mutex<Conversation>,
    ) -> io::Result<Response<Full<Bytes>>> {
        if matches!(*request.method(), Method::GET | Method::HEAD) {
            return Ok(answer(StatusCode::OK, Vec::new()));
        }
        let path = request.uri().path().to_string();
        match (request.method(), path.as_str()) {
            (&Method::POST, "/Discover") => {
                message(request).await?;
                let body = encode(&Discovered {
                    receiver_computer_name: Some(self.settings.lock().unwrap().name.clone()),
                    receiver_model_name: Some(MODEL.into()),
                    receiver_media_capabilities: Some(br#"{"Version":1}"#.to_vec()),
                });
                Ok(answer(StatusCode::OK, body))
            }
            (&Method::POST, "/Ask") => self.asked(decode(&message(request).await?)?, state).await,
            (&Method::POST, "/Upload") => self.uploaded(request, state).await,
            _ => Ok(answer(StatusCode::BAD_REQUEST, Vec::new())),
        }
    }

    async fn asked(
        &self,
        ask: Ask,
        state: &Mutex<Conversation>,
    ) -> io::Result<Response<Full<Bytes>>> {
        let odd = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
        let items = ask.files.into_iter().map(|f| {
            let path = f
                .file_bom_path
                .strip_prefix("./")
                .unwrap_or(&f.file_name)
                .to_string();
            let named = path.rsplit('/').next() == Some(&f.file_name) && !f.file_name.is_empty();
            // At most a folder around it, for a file.
            let deep = path.matches('/').count() > usize::from(!f.file_is_directory);
            if !named || deep || !safe(&path) {
                return Err(odd(
                    "The sender offered a file with a name that isn't safe.",
                ));
            }
            Ok(Item {
                name: f.file_name,
                size: f.file_size,
                directory: f.file_is_directory,
                path,
            })
        });
        let items = items.collect::<io::Result<Vec<_>>>()?;
        if items.is_empty() == ask.items.is_empty() {
            return Err(odd("The sender offered nothing we can take."));
        }
        let (files, message) = if items.is_empty() {
            (links(&ask.items), Some(clean(&ask.items.join("\n"), 2000)))
        } else {
            let each = items.iter().enumerate();
            (
                each.map(|(i, f)| file(i as u32, &f.name, f.size, None))
                    .collect(),
                None,
            )
        };
        let name = clean(&ask.sender_computer_name, 64);
        let name = if name.is_empty() {
            "An Apple device"
        } else {
            &name
        };
        let decision = {
            let mut state = state.lock().unwrap();
            if state.transfer.is_some() {
                return Err(odd("The sender asked twice."));
            }
            let (id, decision) = self.ledger.offer(name, Some(name), message, files);
            state.transfer = Some(id);
            (id, decision)
        };
        let (id, decision) = decision;
        let reason = match timeout(ANSWER_WITHIN, decision).await {
            Ok(Ok(Decision::Accept(dir))) => {
                let settings = self.settings.lock().unwrap().clone();
                let dir = dir.unwrap_or(settings.download_dir);
                let stop = self.ledger.accepted(id, dir.clone());
                if items.is_empty() {
                    let saved = save_links(&dir, &ask.items).await?;
                    self.complete(id, saved);
                } else {
                    state.lock().unwrap().accepted = Some(Accepted { dir, stop, items });
                }
                let body = encode(&Answer {
                    receiver_computer_name: settings.name,
                    receiver_model_name: MODEL.into(),
                });
                return Ok(answer(StatusCode::OK, body));
            }
            Ok(_) => "Declined",
            Err(_) => "Not answered in time",
        };
        let reason = reason.into();
        self.ledger.finish(id, Status::Rejected { reason });
        Ok(answer(StatusCode::UNAUTHORIZED, Vec::new()))
    }

    async fn uploaded(
        &self,
        request: Request<Incoming>,
        state: &Mutex<Conversation>,
    ) -> io::Result<Response<Full<Bytes>>> {
        let kind = request.headers().get(CONTENT_TYPE).map(|v| v.as_bytes());
        let dvzip = match kind {
            Some(b"application/x-dvzip") => true,
            Some(b"application/x-cpio") => false,
            _ => return Ok(answer(StatusCode::NOT_ACCEPTABLE, Vec::new())),
        };
        let (id, mut accepted) = {
            let mut state = state.lock().unwrap();
            let both = state.transfer.zip(state.accepted.take());
            both.ok_or_else(|| io::Error::other("The sender sent files nobody accepted."))?
        };
        let (dir, items) = (accepted.dir, accepted.items);
        tokio::fs::create_dir_all(&dir).await?;
        // Gone with everything in it unless it all arrives.
        let staging = tempfile::Builder::new()
            .prefix(".airdrop-")
            .tempdir_in(&dir)?;
        let (tx, rx) = mpsc::channel::<Bytes>(8);
        let me = self.me().map_err(io::Error::other)?;
        let staged = staging.path().to_path_buf();
        let unpacking = tokio::task::spawn_blocking(move || {
            let from = archive::Incoming::new(rx);
            let mut shown = Instant::now();
            unpack(from, dvzip, &items, &staged, |done| {
                me.ledger.progress(id, done, &mut shown, false);
            })?;
            Ok::<_, io::Error>(items)
        });
        let mut unpacking = std::pin::pin!(unpacking);
        let mut body = request.into_body();
        let mut tx = Some(tx);
        let items = loop {
            tokio::select! {
                // The archive says where it ends; the request may go on.
                done = &mut unpacking => break done.map_err(io::Error::other)??,
                _ = accepted.stop.changed() => {
                    self.ledger.finish(id, cancelled());
                    return Err(io::Error::other("stopped"));
                }
                part = timeout(IDLE, body.frame()), if tx.is_some() => {
                    let part = part.map_err(|_| io::Error::other("The sender went silent."))?;
                    let part = match part {
                        Some(part) => part.map_err(|_| io::Error::other("The sender stopped before everything arrived"))?,
                        None => {
                            tx = None;
                            continue;
                        }
                    };
                    if let (Ok(data), Some(tx)) = (part.into_data(), &tx) {
                        tokio::select! {
                            _ = tx.send(data) => {}
                            _ = accepted.stop.changed() => {
                                self.ledger.finish(id, cancelled());
                                return Err(io::Error::other("stopped"));
                            }
                        }
                    }
                }
            }
        };
        let moving = tokio::task::spawn_blocking(move || {
            let mut saved = Vec::new();
            for (i, item) in items.into_iter().enumerate() {
                let from = staging.path().join(i.to_string());
                if !from.exists() {
                    return Err(io::Error::other(format!("{} never arrived", item.name)));
                }
                let to = unique_path(&dir.join(&item.name));
                std::fs::rename(from, &to)?;
                saved.push(to);
            }
            Ok(saved)
        });
        self.complete(id, moving.await.map_err(io::Error::other)??);
        Ok(answer(StatusCode::OK, Vec::new()))
    }

    /// Everything is in place, where `saved` says, in the order offered.
    fn complete(&self, id: TransferId, saved: Vec<PathBuf>) {
        self.ledger.update(id, |s| {
            s.bytes_done = s.bytes_total;
            for (f, path) in s.files.iter_mut().zip(&saved) {
                f.bytes_done = f.size;
                f.complete = true;
                f.destination = Some(path.clone());
            }
        });
        self.ledger.finish(id, Status::Completed);
        for (index, path) in (0..).zip(saved) {
            self.ledger.emit(Event::FileCompleted { id, index, path });
        }
    }
}

async fn message(request: Request<Incoming>) -> io::Result<Bytes> {
    let body = Limited::new(request.into_body(), MAX_BODY).collect();
    let body = timeout(IDLE, body).await.map_err(io::Error::other)?;
    Ok(body.map_err(io::Error::other)?.to_bytes())
}

/// Write the archive's entries under `to`, each item under its number.
/// Nothing that wasn't offered, and nothing outside.
fn unpack(
    from: impl io::Read,
    dvzip: bool,
    items: &[Item],
    to: &Path,
    mut progress: impl FnMut(u64),
) -> io::Result<()> {
    let refuse = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "The sender sent something it hadn't offered.",
        )
    };
    let offered: u64 = items.iter().fold(0, |n, i| n.saturating_add(i.size));
    let limit = offered.saturating_mul(2).saturating_add(MARGIN);
    let mut done = 0u64;
    archive::read(from, dvzip, |entry| {
        let (name, data) = match entry {
            Entry::Dir(n) => (n, None),
            Entry::File(n, data) => (n, Some(data)),
        };
        let path = name
            .strip_prefix("./")
            .unwrap_or(name)
            .trim_end_matches('/');
        if path == "." || path.is_empty() {
            return Ok(());
        }
        if !safe(path) {
            return Err(refuse());
        }
        let place = items.iter().enumerate().find_map(|(i, item)| {
            let at = to.join(i.to_string());
            if path == item.path {
                return (item.directory == data.is_none()).then_some(at);
            }
            let inside = path.strip_prefix(&item.path)?.strip_prefix('/')?;
            item.directory.then(|| at.join(inside))
        });
        let Some(data) = data else {
            return match place {
                Some(dir) => std::fs::create_dir_all(dir),
                // The folder around a file.
                None if items
                    .iter()
                    .any(|i| i.path.starts_with(&format!("{path}/"))) =>
                {
                    Ok(())
                }
                None => Err(refuse()),
            };
        };
        // A Mac's notes about a file next to it.
        if path.rsplit('/').next().is_some_and(|n| n.starts_with("._")) {
            return Ok(());
        }
        let place = place.ok_or_else(refuse)?;
        std::fs::create_dir_all(place.parent().unwrap_or(to))?;
        let mut out = std::fs::File::create_new(place)?;
        let mut buf = vec![0; 64 << 10];
        loop {
            let n = data.read(&mut buf)?;
            if n == 0 {
                return out.sync_all();
            }
            done += n as u64;
            if done > limit {
                return Err(io::Error::other(
                    "The sender sent far more than it had offered.",
                ));
            }
            io::Write::write_all(&mut out, &buf[..n])?;
            progress(done);
        }
    })
}

fn links(urls: &[String]) -> Vec<FileSummary> {
    let each = urls.iter().enumerate();
    each.map(|(i, u)| file(i as u32, &link_name(u), shortcut(u).len() as u64, None))
        .collect()
}

/// A relative path that stays below where it starts, and reads as what it
/// is: some characters make a name look like another one.
fn safe(path: &str) -> bool {
    let turns = |c| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    path.split('/').all(|name| {
        !matches!(name, "" | "." | "..")
            && name.len() <= 255
            && !name.chars().any(|c| c.is_control() || turns(c))
    })
}

/// Someone else's text, for showing: no control characters, no novels.
fn clean(text: &str, max: usize) -> String {
    let shown = |c: &char| !c.is_control() || *c == '\n';
    text.trim().chars().filter(shown).take(max).collect()
}

/// `https://example.com/a?b` → `example.com.url`.
fn link_name(link: &str) -> String {
    let host = url::Url::parse(link)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .filter(|h| {
            h.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
        });
    format!("{}.url", host.as_deref().unwrap_or("Link"))
}

/// A shortcut file, which desktops open in the browser. Parsing the link
/// first leaves no line break to add other settings with.
fn shortcut(link: &str) -> String {
    match url::Url::parse(link) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => {
            format!("[InternetShortcut]\r\nURL={u}\r\n")
        }
        // Other schemes can start programs: keep those as plain text.
        _ => format!("{}\r\n", clean(link, 4000)),
    }
}

async fn save_links(dir: &Path, urls: &[String]) -> io::Result<Vec<PathBuf>> {
    tokio::fs::create_dir_all(dir).await?;
    let mut saved = Vec::new();
    for link in urls {
        let path = unique_path(&dir.join(link_name(link)));
        tokio::fs::write(&path, shortcut(link)).await?;
        saved.push(path);
    }
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::Plan;

    #[test]
    fn links_become_shortcuts_only_to_the_web() {
        assert_eq!(link_name("https://example.com/a?b=c"), "example.com.url");
        assert_eq!(link_name("not a link"), "Link.url");
        assert_eq!(link_name("https://[::1]/"), "Link.url");
        assert_eq!(
            shortcut("https://example.com/x"),
            "[InternetShortcut]\r\nURL=https://example.com/x\r\n"
        );
        let sneaky = shortcut("https://example.com/\r\nIconFile=\\\\evil\\x");
        assert_eq!(sneaky.lines().count(), 2, "{sneaky}");
        assert!(!shortcut("file:///etc/passwd").contains("URL="));
    }

    #[test]
    fn only_what_was_offered_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("f"), b"data").unwrap();
        let item = |name: &str, path: &str, directory| Item {
            name: name.into(),
            size: 4,
            directory,
            path: path.into(),
        };
        let mut n = 0;
        let mut run = |sent: &str, from: &Path, items: &[Item]| {
            let (tx, mut rx) = mpsc::channel(9);
            Plan::new(&[(sent.to_string(), from.to_path_buf())])
                .unwrap()
                .write(tx);
            let mut bytes = Vec::new();
            while let Some(b) = rx.blocking_recv() {
                bytes.extend(b.unwrap());
            }
            n += 1;
            let to = tmp.path().join(n.to_string());
            std::fs::create_dir(&to).unwrap();
            unpack(&bytes[..], true, items, &to, |_| {}).map(|()| to)
        };
        let f = src.join("f");
        let to = run("f", &f, &[item("f", "f", false)]).unwrap();
        assert_eq!(std::fs::read(to.join("0")).unwrap(), b"data");
        // A folder around the file isn't kept, one that was offered is.
        let to = run("d/f", &f, &[item("f", "d/f", false)]).unwrap();
        assert!(to.join("0").is_file());
        let to = run("d", &src, &[item("d", "d", true)]).unwrap();
        assert!(to.join("0/f").is_file());
        let to = run("._f", &f, &[item("f", "f", false)]).unwrap();
        assert_eq!(std::fs::read_dir(to).unwrap().count(), 0);
        for sent in ["g", "../f", "f/f", "/f", "d/../f"] {
            assert!(run(sent, &f, &[item("f", "f", false)]).is_err(), "{sent}");
        }
        assert!(run("d/../../f", &f, &[item("d", "d", true)]).is_err());
        assert!(!safe("a\u{202e}gpj.exe") && safe("Zoë’s: what?.jpg"));
    }
}
