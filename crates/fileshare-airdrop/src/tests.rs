//! Two computers joined by loopback instead of AWDL: everything above the
//! radio, over real TLS connections.

use super::*;
use fileshare_module::Stream;
use std::{net::Ipv6Addr, path::Path};

struct Loopback {
    /// The devices on the link.
    peers: Mutex<Vec<SocketAddrV6>>,
    probe: Probe,
}

struct LoopbackLink(Vec<SocketAddrV6>);

#[async_trait]
impl Radio for Loopback {
    async fn probe(&self) -> Probe {
        self.probe.clone()
    }
    async fn up(&self) -> io::Result<Arc<dyn Link>> {
        Ok(Arc::new(LoopbackLink(self.peers.lock().unwrap().clone())))
    }
    async fn wake(&self) -> io::Result<Stream> {
        // BlueZ can be busy all the while.
        std::future::pending().await
    }
}

impl Link for LoopbackLink {
    fn address(&self) -> SocketAddrV6 {
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0)
    }
    fn peers(&self) -> Vec<SocketAddrV6> {
        self.0.clone()
    }
    fn alive(&self) -> bool {
        true
    }
}

fn computer(name: &str, dir: &Path, probe: Probe) -> (Arc<AirDrop>, Arc<Loopback>) {
    let radio = Arc::new(Loopback {
        peers: Mutex::default(),
        probe,
    });
    std::fs::create_dir_all(dir).unwrap();
    let airdrop = AirDrop::new(radio.clone(), dir.to_path_buf());
    airdrop.configure(ModuleSettings {
        name: name.into(),
        download_dir: dir.join("inbox"),
        ..ModuleSettings::default()
    });
    (airdrop, radio)
}

/// Alice, who can send to "Bob’s Laptop", and Bob, who takes files.
async fn pair(dir: &Path) -> (Arc<AirDrop>, Arc<AirDrop>, JoinHandle<()>) {
    let (alice, radio) = computer("Alice", &dir.join("alice"), Probe::default());
    let (bob, _) = computer("Bob’s Laptop", &dir.join("bob"), Probe::default());
    let link = bob.link().await.unwrap();
    let (at, server) = bob.listen(&link).await.unwrap();
    radio.peers.lock().unwrap().push(at);
    (alice, bob, server)
}

async fn until<T>(
    events: &mut broadcast::Receiver<Event>,
    mut f: impl FnMut(Event) -> Option<T>,
) -> T {
    let wait = async {
        loop {
            if let Some(t) = f(events.recv().await.unwrap()) {
                return t;
            }
        }
    };
    timeout(Duration::from_secs(20), wait).await.expect("event")
}

fn offer(ev: Event) -> Option<TransferSummary> {
    match ev {
        Event::OfferReceived { transfer } => Some(transfer),
        _ => None,
    }
}

fn ended(ev: Event) -> Option<TransferSummary> {
    use TransferStatus::*;
    match ev {
        Event::TransferUpdated { transfer }
            if !matches!(transfer.status, Offered | AwaitingDecision | Active) =>
        {
            Some(transfer)
        }
        _ => None,
    }
}

#[tokio::test]
async fn files_and_folders_go_across_once_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(src.join("folder/deep")).unwrap();
    std::fs::write(src.join("a.txt"), b"hello").unwrap();
    let big: Vec<u8> = (0..3_000_000u32)
        .map(|i| (i.wrapping_mul(i) >> 7) as u8)
        .collect();
    std::fs::write(src.join("folder/deep/b.bin"), &big).unwrap();
    let (alice, bob, _server) = pair(tmp.path()).await;
    let inbox = tmp.path().join("bob/elsewhere");
    std::fs::create_dir_all(&inbox).unwrap();
    // Something already there is never overwritten.
    std::fs::write(inbox.join("a.txt"), b"old").unwrap();
    let (mut to_alice, mut to_bob) = (alice.subscribe(), bob.subscribe());

    // A straight apostrophe finds the curly one.
    let paths = vec![src.join("a.txt"), src.join("folder")];
    let sent = alice
        .send("airdrop://bob's laptop".into(), paths)
        .await
        .unwrap();
    let o = until(&mut to_bob, offer).await;
    assert_eq!(o.peer_name.as_deref(), Some("Alice"));
    assert_eq!(o.files[0].path, "a.txt");
    assert_eq!(o.files[0].size, 5);
    assert_eq!(o.files[1].path, "folder");
    assert!(!o.peer_verified);
    bob.accept(o.id, Some(inbox.clone())).await.unwrap();

    let got = until(&mut to_bob, ended).await;
    assert_eq!(got.status, TransferStatus::Completed);
    assert_eq!(got.bytes_done, 5 + big.len() as u64);
    assert_eq!(got.files[0].destination, Some(inbox.join("a (1).txt")));
    let done = until(&mut to_alice, ended).await;
    assert_eq!((done.id, done.status), (sent, TransferStatus::Completed));
    assert_eq!(done.bytes_done, done.bytes_total);

    assert_eq!(std::fs::read(inbox.join("a (1).txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(inbox.join("a.txt")).unwrap(), b"old");
    assert_eq!(std::fs::read(inbox.join("folder/deep/b.bin")).unwrap(), big);
    // No staging left behind, and what was found is listed.
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 3);
    assert_eq!(alice.found.lock().unwrap()[0].name, "Bob’s Laptop");
}

/// Ideally files go to whom they were meant for. Many iPhones are just called
/// "iPhone".
#[test]
fn files_go_to_the_one_chosen() {
    let device = |id: &str, name: &str| Device {
        id: id.into(),
        ..by_name(name)
    };
    let listed = [
        device("1", "iPhone"),
        device("2", "iPhone"),
        device("3", "Zoë’s"),
    ];
    for to in &listed {
        for d in &listed {
            assert_eq!(meant(to, &listed, d), to == d);
        }
        // It has a new address since.
        assert!(meant(to, &listed, &device("4", &to.name)));
        assert!(!meant(to, &listed, &device("4", "Mac")));
    }
    // By name alone, listed or not.
    for d in [&listed[2], &device("4", "zoë's")] {
        assert!(meant(&by_name("Zoë's"), &listed, d));
    }
}

#[tokio::test]
async fn declining_reaches_the_sender_who_can_try_again() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("x"), b"x").unwrap();
    let (alice, bob, _server) = pair(tmp.path()).await;
    let (mut to_alice, mut to_bob) = (alice.subscribe(), bob.subscribe());
    let paths = vec![tmp.path().join("x")];
    let id = alice
        .send("airdrop://Bob’s Laptop".into(), paths)
        .await
        .unwrap();
    let o = until(&mut to_bob, offer).await;
    bob.reject(o.id).await.unwrap();
    let e = until(&mut to_alice, ended).await;
    assert!(matches!(e.status, TransferStatus::Rejected { .. }), "{e:?}");
    assert!(!tmp.path().join("bob/inbox").exists());

    // The sender can leave while the other side is being asked.
    alice.retry(id).await.unwrap();
    let o = until(&mut to_bob, offer).await;
    alice.cancel(id).await.unwrap();
    let e = until(&mut to_bob, |ev| ended(ev).filter(|t| t.id == o.id)).await;
    assert!(
        matches!(
            e.status,
            TransferStatus::Cancelled {
                by_local: false,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(bob.accept(o.id, None).await.is_err());
}

#[tokio::test]
async fn stopping_midway_leaves_nothing_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let mut noise = vec![0; 12 << 20];
    getrandom::fill(&mut noise).unwrap();
    std::fs::write(tmp.path().join("noise"), noise).unwrap();
    let (alice, bob, _server) = pair(tmp.path()).await;
    let (mut to_alice, mut to_bob) = (alice.subscribe(), bob.subscribe());
    let paths = vec![tmp.path().join("noise")];
    alice
        .send("airdrop://Bob’s Laptop".into(), paths)
        .await
        .unwrap();
    let o = until(&mut to_bob, offer).await;
    bob.accept(o.id, None).await.unwrap();
    // Files are arriving once there's a staging directory.
    let inbox = tmp.path().join("bob/inbox");
    let arriving = async {
        while !std::fs::read_dir(&inbox).is_ok_and(|mut d| d.next().is_some()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    timeout(Duration::from_secs(20), arriving).await.unwrap();
    bob.cancel(o.id).await.unwrap();
    let e = until(&mut to_bob, ended).await;
    assert!(
        matches!(e.status, TransferStatus::Cancelled { by_local: true, .. }),
        "{e:?}"
    );
    let e = until(&mut to_alice, ended).await;
    assert!(matches!(e.status, TransferStatus::Failed { .. }), "{e:?}");
    assert_eq!(std::fs::read_dir(inbox).unwrap().count(), 0);
}

#[tokio::test]
async fn links_are_saved_as_shortcuts() {
    let tmp = tempfile::tempdir().unwrap();
    let (alice, bob, _server) = pair(tmp.path()).await;
    let mut to_bob = bob.subscribe();
    let at = alice.link().await.unwrap().peers()[0];
    let url = "https://example.com/page";
    // Only iPhones send links, so by hand.
    let send = send::offer_links(at, vec![url.into()]);
    let take = async {
        let o = until(&mut to_bob, offer).await;
        assert_eq!(o.message.as_deref(), Some(url));
        bob.accept(o.id, None).await.unwrap();
        until(&mut to_bob, ended).await
    };
    let (sent, got) = tokio::join!(send, take);
    assert!(sent.unwrap());
    assert_eq!(got.status, TransferStatus::Completed);
    let saved = std::fs::read_to_string(tmp.path().join("bob/inbox/example.com.url")).unwrap();
    assert!(saved.contains(&format!("URL={url}")), "{saved}");
}

#[tokio::test]
async fn it_says_what_stands_in_the_way() {
    let tmp = tempfile::tempdir().unwrap();
    for (channel, fine) in [(6, true), (44, true), (36, false)] {
        let probe = Probe {
            channel: Some(channel),
            ..Probe::default()
        };
        let (bob, _) = computer("Bob", tmp.path(), probe);
        assert_eq!(bob.view().await.note.is_none(), fine, "{channel}");
        assert_eq!(bob.view().await.problem, None);
    }

    let probe = Probe {
        problem: Some("Connect to Wi-Fi first.".into()),
        ..Probe::default()
    };
    let (bob, _) = computer("Bob", tmp.path(), probe);
    let refused = bob.start_receiving().await.err().expect("refused");
    assert_eq!(refused.to_string(), "Connect to Wi-Fi first.");
    let view = bob.view().await;
    assert_eq!(view.problem.as_deref(), Some("Connect to Wi-Fi first."));
    // Nothing to do about it but what doesn't need the radio.
    let ids = |view: View| view.actions.into_iter().map(|a| a.id).collect::<Vec<_>>();
    assert_eq!(ids(view), [ALWAYS]);

    // A helper from another version, which can't do anything with this one.
    let probe = Probe {
        version: Some("0.0.1".into()),
        problem: Some("Finish the update first.".into()),
        ..Probe::default()
    };
    let (bob, _) = computer("Bob", tmp.path(), probe);
    assert_eq!(ids(bob.view().await), [SETUP, ALWAYS]);
}

#[tokio::test]
async fn it_does_what_the_user_asks() {
    let tmp = tempfile::tempdir().unwrap();
    let (alice, bob, _server) = pair(tmp.path()).await;
    let act = |action: &str, on| Act {
        action: action.into(),
        on,
        text: None,
    };
    let action = |view: &View, id: &str| view.actions.iter().find(|a| a.id == id).cloned();

    alice.act(act(LOOK, None)).await.unwrap();
    assert!(action(&alice.view().await, LOOK).unwrap().busy);
    let found = async {
        loop {
            if let Some(p) = alice.view().await.people.first() {
                return p.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let found = timeout(Duration::from_secs(10), found).await.unwrap();
    assert_eq!(found.name, "Bob’s Laptop");
    assert!(alice.handles(&found.to));

    let title = |view: &View| action(view, RECEIVE).map(|a| a.title);
    let ask = Some("Receive for 10 minutes".to_string());
    assert_eq!(title(&bob.view().await), ask);
    bob.act(act(RECEIVE, None)).await.unwrap();
    assert_eq!(title(&bob.view().await).as_deref(), Some("Stop receiving"));
    bob.act(act(RECEIVE, None)).await.unwrap();
    assert_eq!(title(&bob.view().await), ask);

    // The setting survives a restart, and leaves nothing to ask for.
    bob.act(act(ALWAYS, Some(true))).await.unwrap();
    let (bob, _) = computer("Bob", &tmp.path().join("bob"), Probe::default());
    let view = bob.view().await;
    assert_eq!(action(&view, ALWAYS).unwrap().on, Some(true));
    assert_eq!(title(&view), None);
    assert!(bob.act(act("dance", None)).await.is_err());
}
