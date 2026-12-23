//! Giving files: `/Discover` to learn who a device is, then `/Ask` and
//! `/Upload` on one connection.

use crate::{
    archive::Plan,
    messages::{
        decode, encode, type_of, Ask, AskFile, Discovered, Empty, Id, TransferType, MAX_BODY, MODEL,
    },
    tls,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Either, Full, Limited};
use hyper::{
    body::{Body, Frame, Incoming, SizeHint},
    client::conn::http1::{Builder, SendRequest},
    header::{CONTENT_TYPE, USER_AGENT},
    Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use socket2::SockRef;
use std::{
    io,
    net::SocketAddrV6,
    path::PathBuf,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    net::TcpSocket,
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};

const ANSWER_WITHIN: Duration = Duration::from_secs(10);
/// How long to wait for the other person to accept.
const ACCEPT_WITHIN: Duration = Duration::from_secs(60);
/// An upload that gets no further for this long has failed.
const STALLED: Duration = Duration::from_secs(30);

type Request_ = Either<Full<Bytes>, Upload>;

/// A connection; closed when dropped.
struct Connection {
    http: SendRequest<Request_>,
    _task: JoinSet<()>,
}

fn late(what: &'static str) -> impl Fn(tokio::time::error::Elapsed) -> io::Error {
    move |_| io::Error::new(io::ErrorKind::TimedOut, what)
}

/// The Realtek driver has the card reserve the channel before each frame of more
/// than 1024 bytes. While it visits another channel that takes forever.
const SEGMENT: u32 = 900;

async fn connect(to: SocketAddrV6) -> io::Result<Connection> {
    let connecting = async {
        let socket = TcpSocket::new_v6()?;
        SockRef::from(&socket).set_tcp_mss(SEGMENT)?;
        let stream = socket.connect(to.into()).await?;
        stream.set_nodelay(true)?;
        let tls = tls::connect(stream).await?;
        let mut http = Builder::new();
        http.title_case_headers(true);
        http.handshake(TokioIo::new(tls))
            .await
            .map_err(io::Error::other)
    };
    let connected = timeout(ANSWER_WITHIN, connecting).await;
    let (http, connection) = connected.map_err(late("The device didn't answer."))??;
    let mut task = JoinSet::new();
    task.spawn(async move { drop(connection.await) });
    Ok(Connection { http, _task: task })
}

fn post(path: &str, kind: &str) -> hyper::http::request::Builder {
    Request::post(path)
        .header(USER_AGENT, "AirDrop/1.0")
        .header(CONTENT_TYPE, kind)
}

impl Connection {
    async fn message(&mut self, path: &str, body: Vec<u8>) -> io::Result<Response<Incoming>> {
        let request = post(path, "application/octet-stream");
        let request = request
            .body(Either::Left(Full::from(body)))
            .map_err(io::Error::other)?;
        self.http
            .send_request(request)
            .await
            .map_err(io::Error::other)
    }
}

/// Who is at `to`, if it wants to be seen.
pub async fn discover(to: SocketAddrV6) -> io::Result<Option<(String, Option<String>)>> {
    let mut connection = connect(to).await?;
    let asking = async {
        // An empty list: we have nothing to prove who we are with.
        let empty = encode(&Empty {});
        let answer = connection.message("/Discover", empty).await?;
        let body = Limited::new(answer.into_body(), MAX_BODY).collect().await;
        decode::<Discovered>(&body.map_err(io::Error::other)?.to_bytes())
    };
    let answer = timeout(ANSWER_WITHIN, asking).await;
    let answer = answer.map_err(late("The device didn't answer."))??;
    let model = answer.receiver_model_name;
    Ok(answer.receiver_computer_name.map(|name| (name, model)))
}

/// Offer `items`, files and folders by the name they arrive under, and send
/// them if the other person accepts: whether they did. `progress` hears of
/// the share sent, in thousandths, once they have.
pub async fn send(
    to: SocketAddrV6,
    me: &str,
    items: Vec<(String, PathBuf)>,
    mut progress: impl FnMut(u64),
) -> io::Result<bool> {
    let planned = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        for item in &items {
            let directory = item.1.is_dir();
            files.push(AskFile {
                file_type: type_of(&item.0, directory).into(),
                file_size: Plan::new(std::slice::from_ref(item))?.content(),
                file_bom_path: format!("./{}", item.0),
                file_is_directory: directory,
                file_name: item.0.clone(),
                ..AskFile::default()
            });
        }
        Ok::<_, io::Error>((files, Plan::new(&items)?))
    });
    let (files, plan) = planned.await.map_err(io::Error::other)??;
    let r: [u8; 16] = crate::random()?;
    let hex = r.map(|b| format!("{b:02X}")).concat();
    // A version 4 UUID.
    let id = format!(
        "{}-{}-4{}-A{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..]
    );
    let ask = Ask {
        sender_computer_name: me.into(),
        sender_model_name: MODEL.into(),
        sender_id: hex[..12].to_lowercase(),
        bundle_id: "com.apple.finder".into(),
        transfer_id: Some(Id { id: id.clone() }),
        transfer_type: Some(TransferType {
            files: Some(Empty {}),
            links: None,
        }),
        files,
        ..Ask::default()
    };
    let mut connection = connect(to).await?;
    // Apple's devices say no by closing the connection as often as in words.
    let answer = timeout(ACCEPT_WITHIN, connection.message("/Ask", encode(&ask))).await;
    match answer {
        Ok(Ok(a)) if a.status() == StatusCode::OK => {
            // To its end, or the connection can't be used again.
            let rest = a.into_body().collect();
            timeout(ANSWER_WITHIN, rest)
                .await
                .map_err(late("The device stopped answering."))?
                .map_err(io::Error::other)?;
        }
        _ => return Ok(false),
    }
    progress(0);

    let (tx, from) = mpsc::channel(8);
    let (sent, mut seen) = watch::channel(0);
    let total = plan.framed_len();
    let body = Upload {
        from,
        left: total,
        total,
        sent,
    };
    tokio::task::spawn_blocking(move || plan.write(tx));
    let request = post("/Upload", "application/x-dvzip")
        .header("TransferID", id)
        .header("TotalBytes", "0")
        .body(Either::Right(body))
        .map_err(io::Error::other)?;
    connection.http.ready().await.map_err(io::Error::other)?;
    let mut answer = std::pin::pin!(connection.http.send_request(request));
    let mut going = true;
    loop {
        tokio::select! {
            biased;
            answer = &mut answer => {
                let status = answer.map_err(|_| io::Error::other("The other side stopped the transfer."))?.status();
                return if status == StatusCode::OK {
                    Ok(true)
                } else {
                    Err(io::Error::other(format!("The device didn't take the files ({status}).")))
                };
            }
            more = seen.changed(), if going => match more {
                Ok(()) => progress(u64::from(*seen.borrow_and_update())),
                Err(_) => going = false,
            },
            () = tokio::time::sleep(STALLED) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "The device stopped answering."));
            }
        }
    }
}

struct Upload {
    from: mpsc::Receiver<io::Result<Bytes>>,
    left: u64,
    total: u64,
    /// Thousandths.
    sent: watch::Sender<u32>,
}

impl Body for Upload {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let next = std::task::ready!(self.from.poll_recv(cx));
        Poll::Ready(next.map(|b| {
            let b = b?;
            self.left = self.left.saturating_sub(b.len() as u64);
            let share = u128::from(self.total - self.left) * 1000 / u128::from(self.total.max(1));
            self.sent.send_replace(share as u32);
            Ok(Frame::data(b))
        }))
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

/// Offer links, as an iPhone does: they travel in the question.
#[cfg(test)]
pub async fn offer_links(to: SocketAddrV6, items: Vec<String>) -> io::Result<bool> {
    let ask = Ask {
        items,
        ..Ask::default()
    };
    let answer = connect(to).await?.message("/Ask", encode(&ask)).await?;
    Ok(answer.status() == StatusCode::OK)
}
