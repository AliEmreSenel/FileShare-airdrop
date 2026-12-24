//! Taking files: one TLS connection from a sender, its offer shown like any
//! other, and what it uploads staged next to where it goes.

use crate::{
    archive::{Archive, Entry},
    messages::{decode, encode, Answer, Ask, AskFile, Discovered, MAX_BODY, MODEL},
    AirDrop,
};
use bytes::Bytes;
use fileshare_module::core::{
    engine::{place, unique_path, Event, FileSummary},
    manifest::TransferId,
    store::Status,
};
use fileshare_module::ipc::{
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
        let unsafe_name = || odd("The sender offered a file with a name that isn't safe.");
        let items = ask
            .files
            .into_iter()
            .map(|f| item(f).ok_or_else(unsafe_name));
        let items = items.collect::<io::Result<Vec<_>>>()?;
        if items.is_empty() == ask.items.is_empty() {
            return Err(odd("The sender offered nothing we can take."));
        }
        let (files, message) = if items.is_empty() {
            let shown: Vec<_> = ask.items.iter().map(|link| clean(link, 2000)).collect();
            let shown = shown.join("\n").chars().take(2000).collect();
            (links(&ask.items), Some(shown))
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
        let mut reason = "Declined";
        let taken = match timeout(ANSWER_WITHIN, decision).await {
            Ok(Ok(Decision::Accept(dir))) => {
                let usual = || self.settings.lock().unwrap().download_dir.clone();
                let dir = dir.unwrap_or_else(usual);
                let stop = self.ledger.accepted(id, dir.clone());
                stop.map(|stop| (dir, stop))
            }
            Ok(_) => None,
            Err(_) => {
                reason = "Not answered in time";
                None
            }
        };
        if let Some((dir, stop)) = taken {
            if items.is_empty() {
                let saved = save_links(&dir, &ask.items)?;
                self.complete(id, saved);
            } else {
                state.lock().unwrap().accepted = Some(Accepted { dir, stop, items });
            }
            let body = encode(&Answer {
                receiver_computer_name: self.settings.lock().unwrap().name.clone(),
                receiver_model_name: MODEL.into(),
            });
            return Ok(answer(StatusCode::OK, body));
        }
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
        std::fs::create_dir_all(&dir)?;
        // Gone with everything in it unless it all arrives.
        let staging = tempfile::Builder::new()
            .prefix(".airdrop-")
            .tempdir_in(&dir)?;
        let (tx, rx) = mpsc::channel::<Bytes>(8);
        let mut shown = Instant::now();
        let unpacking = unpack(Archive::new(rx, dvzip), &items, staging.path(), |done| {
            self.ledger.progress(id, done, &mut shown, false);
        });
        let mut body = request.into_body();
        let receiving = async move {
            loop {
                let part = timeout(IDLE, body.frame()).await;
                match part.map_err(|_| "The sender went silent.")? {
                    Some(Ok(part)) => {
                        if let Ok(data) = part.into_data() {
                            let _ = tx.send(data).await;
                        }
                    }
                    Some(Err(_)) => return Err("The sender stopped before everything arrived"),
                    None => break,
                }
            }
            // The archive says where it ends.
            drop(tx);
            std::future::pending::<std::result::Result<(), &str>>().await
        };
        tokio::select! {
            biased;
            _ = accepted.stop.changed() => {
                self.ledger.finish(id, cancelled());
                return Err(io::Error::other("stopped"));
            }
            unpacked = unpacking => unpacked?,
            failed = receiving => failed.map_err(io::Error::other)?,
        }
        let mut saved = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            let from = staging.path().join(i.to_string());
            if !from.exists() {
                return Err(io::Error::other(format!("{} never arrived", item.name)));
            }
            let to = place(&from, &dir.join(&item.name), |_| Ok(()));
            saved.push(to.map_err(io::Error::other)?);
        }
        self.complete(id, saved);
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
async fn unpack(
    mut archive: Archive,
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
    while let Some(entry) = archive.next().await? {
        let (name, folder) = match &entry {
            Entry::Dir(n) => (n, true),
            Entry::File(n) => (n, false),
        };
        let path = name
            .strip_prefix("./")
            .unwrap_or(name)
            .trim_end_matches('/');
        if path == "." || path.is_empty() {
            continue;
        }
        if !safe(path) {
            return Err(refuse());
        }
        let place = items.iter().enumerate().find_map(|(i, item)| {
            let at = to.join(i.to_string());
            if path == item.path {
                return (item.directory == folder).then_some(at);
            }
            let inside = path.strip_prefix(&item.path)?.strip_prefix('/')?;
            item.directory.then(|| at.join(inside))
        });
        if folder {
            let around = |i: &Item| i.path.starts_with(&format!("{path}/"));
            match place {
                Some(dir) => std::fs::create_dir_all(dir)?,
                // The folder around a file.
                None if items.iter().any(around) => {}
                None => return Err(refuse()),
            }
            continue;
        }
        // A Mac's notes about a file next to it.
        if path.rsplit('/').next().is_some_and(|n| n.starts_with("._")) {
            continue;
        }
        let place = place.ok_or_else(refuse)?;
        std::fs::create_dir_all(place.parent().unwrap_or(to))?;
        let mut out = std::fs::File::create_new(place)?;
        while let Some(data) = archive.data().await? {
            done += data.len() as u64;
            if done > limit {
                return Err(io::Error::other(
                    "The sender sent far more than it had offered.",
                ));
            }
            io::Write::write_all(&mut out, &data)?;
            progress(done);
        }
        out.sync_all()?;
    }
    Ok(())
}

fn links(urls: &[String]) -> Vec<FileSummary> {
    let each = urls.iter().enumerate();
    each.map(|(i, u)| file(i as u32, &link_name(u), shortcut(u).len() as u64, None))
        .collect()
}

/// What was offered, if it can be saved under the name it's shown by.
fn item(f: AskFile) -> Option<Item> {
    let path = f.file_bom_path.strip_prefix("./");
    let path = path.unwrap_or(&f.file_name).to_string();
    let named = path.rsplit('/').next() == Some(&f.file_name);
    // At most a folder around it, for a file.
    let deep = path.matches('/').count() > usize::from(!f.file_is_directory);
    (named && !deep && safe(&path)).then_some(Item {
        path,
        name: f.file_name,
        size: f.file_size,
        directory: f.file_is_directory,
    })
}

/// A relative path that stays below where it starts, and reads as what it is.
fn safe(path: &str) -> bool {
    path.split('/').all(|name| {
        !matches!(name, "" | "." | "..") && name.len() <= 255 && !name.chars().any(hidden)
    })
}

/// Not seen itself, but in what's around it: some characters make a name look
/// like another one.
fn hidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Someone else's text, for showing: one line, as it is, and no novels.
fn clean(text: &str, max: usize) -> String {
    let shown = text.trim().chars().filter(|c| !hidden(*c));
    shown.take(max).collect()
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

fn save_links(dir: &Path, urls: &[String]) -> io::Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    let mut saved = Vec::new();
    for link in urls {
        let path = unique_path(&dir.join(link_name(link)));
        std::fs::write(&path, shortcut(link))?;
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

    #[tokio::test]
    async fn only_what_was_offered_is_written() {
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
        let n = std::cell::Cell::new(0);
        let run = async |sent: &str, from: &Path, items: &[Item]| {
            let (tx, mut framed) = mpsc::channel(9);
            let plan = Plan::new(&[(sent.to_string(), from.to_path_buf())]);
            plan.unwrap().write(tx).await;
            let (tx, rx) = mpsc::channel(9);
            while let Some(b) = framed.recv().await {
                tx.send(b.unwrap()).await.unwrap();
            }
            drop(tx);
            n.set(n.get() + 1);
            let to = tmp.path().join(n.get().to_string());
            std::fs::create_dir(&to).unwrap();
            let unpacked = unpack(Archive::new(rx, true), items, &to, |_| {}).await;
            unpacked.map(|()| to)
        };
        let f = src.join("f");
        let to = run("f", &f, &[item("f", "f", false)]).await.unwrap();
        assert_eq!(std::fs::read(to.join("0")).unwrap(), b"data");
        // A folder around the file isn't kept, one that was offered is.
        let to = run("d/f", &f, &[item("f", "d/f", false)]).await.unwrap();
        assert!(to.join("0").is_file());
        let to = run("d", &src, &[item("d", "d", true)]).await.unwrap();
        assert!(to.join("0/f").is_file());
        let to = run("._f", &f, &[item("f", "f", false)]).await.unwrap();
        assert_eq!(std::fs::read_dir(to).unwrap().count(), 0);
        for sent in ["g", "../f", "f/f", "/f", "d/../f"] {
            assert!(
                run(sent, &f, &[item("f", "f", false)]).await.is_err(),
                "{sent}"
            );
        }
        assert!(run("d/../../f", &f, &[item("d", "d", true)]).await.is_err());
        assert!(!safe("a\u{202e}gpj.exe") && safe("Zoë’s: what?.jpg"));
        let shown = clean(" Mom\n\u{202e}reversed\u{7}", 64);
        assert_eq!(shown, "Momreversed");
    }

    /// Ideally a stranger can write what was accepted, where it was accepted
    /// to, and nothing else. So for all names made of these,
    /// offered and sent: what's on the disk afterwards is what was offered, and
    /// the system agrees that it's below where it should be.
    #[tokio::test]
    async fn whatever_is_offered_and_sent_only_that_is_written() {
        const PARTS: [&str; 6] = ["a", "b", "._a", "..", ".", ""];
        let mut names: Vec<String> = PARTS.map(String::from).into();
        names.extend(PARTS.iter().flat_map(|a| PARTS.map(|b| format!("{a}/{b}"))));
        names.extend(names.clone().iter().map(|n| format!("./{n}")));
        let deeper = PARTS
            .iter()
            .flat_map(|a| PARTS.map(|b| format!("a/{a}/{b}")));
        let anything: Vec<_> = names.iter().cloned().chain(deeper).collect();
        let parts = |path: &str| {
            let parts = Path::new(path).components().map(|c| match c {
                std::path::Component::CurDir => Some(None),
                std::path::Component::Normal(n) => Some(Some(n.to_owned())),
                _ => None,
            });
            Some(
                parts
                    .collect::<Option<Vec<_>>>()?
                    .into_iter()
                    .flatten()
                    .collect::<PathBuf>(),
            )
        };
        let entry = |name: &str, directory: bool, data: &str| {
            let mode = if directory { "040755" } else { "100644" };
            let z = "000000";
            format!(
                "070707{z}{z}{mode}{z}{z}{z}{z}00000000000{:06o}{:011o}{name}\0{data}",
                name.len() + 1,
                data.len()
            )
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut written = 0;
        for (offered, directory) in names.iter().flat_map(|n| [(n, false), (n, true)]) {
            for named in PARTS.map(String::from).iter().chain([offered]) {
                let Some(item) = item(AskFile {
                    file_name: named.clone(),
                    file_bom_path: offered.clone(),
                    file_is_directory: directory,
                    ..AskFile::default()
                }) else {
                    continue;
                };
                // It's saved as one thing in the folder, by the name shown.
                let name = parts(&item.name).expect("a plain name");
                assert_eq!(name.as_os_str(), &*item.name);
                assert_eq!(name.components().count(), 1);
                for (sent, folder) in anything.iter().flat_map(|n| [(n, false), (n, true)]) {
                    let to = tmp.path().join("1/2/3");
                    std::fs::create_dir_all(&to).unwrap();
                    let data = if folder { "" } else { "data" };
                    let sent_all = entry(sent, folder, data) + &entry("TRAILER!!!", false, "");
                    let (tx, rx) = mpsc::channel(1);
                    let len = (1u32 << 31 | sent_all.len() as u32).to_be_bytes();
                    tx.try_send([&len, sent_all.as_bytes()].concat().into())
                        .unwrap();
                    drop(tx);
                    let items = std::slice::from_ref(&item);
                    let result = unpack(Archive::new(rx, true), items, &to, |_| {}).await;

                    let mut found = Vec::new();
                    let mut look = vec![tmp.path().to_path_buf()];
                    while let Some(dir) = look.pop() {
                        for e in std::fs::read_dir(dir).unwrap() {
                            let at = e.unwrap().path();
                            if at.is_dir() {
                                look.push(at);
                            } else {
                                found.push(at);
                            }
                        }
                    }
                    let what = format!("{item:?}, sent {sent:?} ({folder}): {result:?}, {found:?}");
                    let offered = parts(&item.path).expect("a safe path");
                    let is_it = parts(sent).and_then(|sent| {
                        let rest = sent.strip_prefix(&offered).ok()?.to_owned();
                        let whole = rest.as_os_str().is_empty();
                        (!folder && whole != directory).then(|| match whole {
                            true => to.join("0"),
                            false => to.join("0").join(rest),
                        })
                    });
                    match (&found[..], is_it) {
                        ([], _) => {}
                        ([one], Some(right)) if *one == right => written += 1,
                        _ => panic!("{what}"),
                    }
                    std::fs::remove_dir_all(tmp.path().join("1")).unwrap();
                }
            }
        }
        // And it isn't by refusing everything.
        assert!(written > 20, "{written}");
    }
}
