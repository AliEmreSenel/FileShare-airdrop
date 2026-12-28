//! AirDrop for FileShare: files to and from iPhones, iPads and Macs nearby,
//! shown and controlled like FileShare's own transfers.
//!
//! The Wi-Fi link comes from the `fileshare-awdl` service ([`awdl`]), without
//! taking Wi-Fi away. Without an Apple-signed identity this works while the
//! Apple device is set to *Everyone for 10 Minutes*, and neither side knows
//! who the other really is: every offer is asked about. See docs/HOW.md.

mod archive;
pub mod awdl;
mod mdns;
mod messages;
mod receive;
mod send;
mod tls;

use async_trait::async_trait;
use awdl::{Link, Probe, Radio};
use fileshare_module::core::{
    engine::{walk::Walk, Event, FileSummary, Status, TransferSummary},
    manifest::TransferId,
};
use fileshare_module::ipc::{
    ledger::{broken, cancelled, file},
    Decision, IpcError, Ledger, Result, TransferBridge,
};
use fileshare_module::{data, open, run, Act, Action, Guest, ModuleSettings, Open, Person, View};
use mdns::Announcement;
use std::{
    collections::HashSet,
    future::Future,
    io,
    net::{SocketAddr, SocketAddrV6},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{broadcast, watch, Notify, Semaphore},
    task::JoinHandle,
    time::timeout,
};

/// The module, until it's told to stop: what its `main` does, or a FileShare
/// it's compiled into (`docs/MODULES.md` there).
pub async fn airdrop() -> Result<()> {
    let airdrop = AirDrop::new(Arc::new(awdl::Service), data());
    run(airdrop, AirDrop::run).await
}

const SCHEME: &str = "airdrop://";
/// How long to look for devices when asked to. A sleeping iPhone takes up to
/// 15 s to turn AirDrop on.
const LOOK_FOR: Duration = Duration::from_secs(20);
/// How long to look for the one files are going to.
const REACH_WITHIN: Duration = Duration::from_secs(40);
/// How long the radio stays up after looking, for what was found.
const LINGER: Duration = Duration::from_secs(60);
const TICK: Duration = Duration::from_secs(3);
const PROBE_EVERY: Duration = Duration::from_secs(5);
const RETRY_AFTER: Duration = Duration::from_secs(30);
const VISIBLE_FOR: Duration = Duration::from_secs(10 * 60);
/// The channels every Apple device is on now and then.
const AWDL: [u8; 3] = [6, 44, 149];
/// Connections served at once: anyone nearby can open them.
const MAX_CONNECTIONS: usize = 16;

/// What the user can do.
const LOOK: &str = "look";
const RECEIVE: &str = "receive";
const SETUP: &str = "setup";
/// A setting, on while the file of this name is there.
const ALWAYS: &str = "always";

/// An Apple device that takes files now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// Send to `airdrop://` and this. Good for as long as the device keeps
    /// its address, some minutes; its name works too.
    pub id: String,
    pub name: String,
    /// `iPhone17,1` and the like.
    pub model: Option<String>,
}

fn person(d: &Device) -> Person {
    let model = d.model.as_deref().unwrap_or("");
    let kinds = ["iPhone", "iPad", "Mac"];
    let kind = kinds.into_iter().find(|k| model.contains(k));
    Person {
        to: format!("{SCHEME}{}", d.id),
        name: d.name.clone(),
        detail: format!("{} nearby", kind.unwrap_or("Apple device")),
        online: true,
        ..Person::default()
    }
}

/// Taking files, until dropped.
struct Receiving {
    link: Arc<dyn Link>,
    server: JoinHandle<()>,
    announcement: Option<Announcement>,
}

impl Receiving {
    async fn stop(mut self) {
        if let Some(a) = self.announcement.take() {
            a.stop().await;
        }
    }
}

impl Drop for Receiving {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[derive(Default)]
struct State {
    receiving: bool,
    /// Why not, although it should be.
    problem: Option<String>,
    /// Asked to be visible until then.
    visible_until: Option<Instant>,
    looking: bool,
    setting_up: bool,
    /// How the last thing asked for went, when there's something to say.
    note: Option<String>,
}

pub struct AirDrop {
    /// Ourselves, for work that outlives a call through `&self`.
    me: Weak<AirDrop>,
    radio: Arc<dyn Radio>,
    settings: Mutex<ModuleSettings>,
    /// Where the module's own settings are.
    data: PathBuf,
    ledger: Ledger,
    /// The link while anyone uses it: it goes down with the last user.
    link: tokio::sync::Mutex<Option<Weak<dyn Link>>>,
    found: Mutex<Vec<Device>>,
    probed: tokio::sync::Mutex<Option<(Instant, Probe)>>,
    state: Mutex<State>,
    /// Wakes `run` when what it should do changed.
    changed: Notify,
}

impl AirDrop {
    pub fn new(radio: Arc<dyn Radio>, data: PathBuf) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            radio,
            // FileShare says before anything else.
            settings: Mutex::default(),
            data,
            ledger: Ledger::new(SCHEME),
            link: tokio::sync::Mutex::new(None),
            found: Mutex::default(),
            probed: Default::default(),
            state: Mutex::default(),
            changed: Notify::new(),
        })
    }

    fn me(&self) -> Result<Arc<Self>> {
        let gone = || IpcError::Protocol("AirDrop is shutting down.".into());
        self.me.upgrade().ok_or_else(gone)
    }

    /// The link, brought up unless it is already.
    async fn link(&self) -> io::Result<Arc<dyn Link>> {
        let mut slot = self.link.lock().await;
        if let Some(link) = slot.as_ref().and_then(Weak::upgrade) {
            if link.alive() {
                return Ok(link);
            }
        }
        if let Some(problem) = self.radio.probe().await.problem {
            return Err(io::Error::other(problem));
        }
        let link = self.radio.up().await?;
        *slot = Some(Arc::downgrade(&link));
        Ok(link)
    }

    // ---- receiving ----------------------------------------------------------

    /// Seconds left of being visible because someone asked.
    fn visible_for(&self) -> Option<u64> {
        let until = self.state.lock().unwrap().visible_until?;
        let left = until.checked_duration_since(Instant::now())?;
        Some(left.as_secs() + 1)
    }

    /// Take files while the settings say so or someone asked, until `shut`.
    pub async fn run(self: Arc<Self>, mut shut: watch::Receiver<bool>) {
        let mut receiving: Option<Receiving> = None;
        let mut retry_at = Instant::now();
        let mut tick = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                _ = shut.changed() => break,
                _ = self.changed.notified() => retry_at = Instant::now(),
                _ = tick.tick() => {}
            }
            let want = self.visible_for().is_some() || self.always();
            let lost = match &receiving {
                Some(r) => !r.link.alive(),
                None => false,
            };
            if lost || !want {
                if let Some(r) = receiving.take() {
                    r.stop().await;
                    tracing::info!("no longer visible to AirDrop");
                }
            }
            let mut problem = None;
            if want && receiving.is_none() {
                if Instant::now() < retry_at {
                    continue;
                }
                match self.start_receiving().await {
                    Ok(r) => {
                        tracing::info!("visible to AirDrop");
                        receiving = Some(r);
                    }
                    Err(e) => {
                        retry_at = Instant::now() + RETRY_AFTER;
                        problem = Some(e.to_string());
                    }
                }
            }
            let mut state = self.state.lock().unwrap();
            if problem.is_some() && state.problem != problem {
                tracing::warn!(problem, "can't take files over AirDrop");
            }
            state.receiving = receiving.is_some();
            state.problem = problem;
        }
        if let Some(r) = receiving {
            r.stop().await;
        }
    }

    async fn start_receiving(&self) -> io::Result<Receiving> {
        let link = self.link().await?;
        let (at, server) = self.listen(&link).await?;
        let mut receiving = Receiving {
            link: link.clone(),
            server,
            announcement: None,
        };
        // The same for as long as the link is, so a restart doesn't leave
        // two of us in the iPhone's list.
        let id: String = at.ip().octets()[10..]
            .iter()
            .fold(String::new(), |s, b| s + &format!("{b:02x}"));
        receiving.announcement = Some(Announcement::new(&id, at).await?);
        Ok(receiving)
    }

    /// Take connections on `link`.
    async fn listen(&self, link: &Arc<dyn Link>) -> io::Result<(SocketAddrV6, JoinHandle<()>)> {
        let acceptor = tls::acceptor()?;
        let listener = TcpListener::bind(link.address()).await?;
        let SocketAddr::V6(at) = listener.local_addr()? else {
            return Err(io::Error::other("AirDrop needs IPv6"));
        };
        let me = self.me().map_err(io::Error::other)?;
        let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        // Held by each connection, so one that is under way outlives the
        // switch being turned off.
        let link = link.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    // Out of file descriptors, say: don't spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                tracing::debug!(%peer, "AirDrop connection");
                let (me, link) = (me.clone(), link.clone());
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _held = (slot, link);
                    let _ = stream.set_nodelay(true);
                    match timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                        Ok(Ok(tls)) => me.serve(tls).await,
                        Ok(Err(e)) => tracing::debug!(%peer, error = %e, "AirDrop handshake"),
                        Err(_) => {}
                    }
                });
            }
        });
        Ok((at, server))
    }

    // ---- sending ------------------------------------------------------------

    /// Ask everything on `link` who it is until `within` is over or `wanted`
    /// answers. What answers is listed as it does.
    ///
    /// Devices are asked directly where Apple's listen: iPhones often don't
    /// hear or answer mDNS from here.
    async fn look(
        &self,
        link: &Arc<dyn Link>,
        within: Duration,
        wanted: impl Fn(&Device) -> bool,
    ) -> Option<SocketAddrV6> {
        let deadline = Instant::now() + within;
        let mut answered = HashSet::new();
        while Instant::now() < deadline {
            let waiting = link.peers().into_iter().filter(|at| !answered.contains(at));
            let asks = waiting.map(|at| async move {
                // Refused or unanswered until the device has woken up.
                let (name, model) = timeout(TICK, send::discover(at)).await.ok()?.ok()??;
                let id = at.ip().to_string();
                Some((at, Device { id, name, model }))
            });
            for (at, device) in futures::future::join_all(asks).await.into_iter().flatten() {
                answered.insert(at);
                let found = wanted(&device);
                let mut list = self.found.lock().unwrap();
                // Whoever goes by its name and is gone was probably this one,
                // which has a new address now and then.
                let here: Vec<_> = link.peers().iter().map(|p| p.ip().to_string()).collect();
                let gone = |d: &Device| same_name(&d.name, &device.name) && !here.contains(&d.id);
                list.retain(|d| d.id != device.id && !gone(d));
                list.push(device);
                if found {
                    return Some(at);
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        None
    }

    /// Do `work` while waking Apple devices up over Bluetooth. Without it only
    /// those with AirDrop open already are found.
    async fn awake<T>(&self, work: impl Future<Output = T>) -> T {
        let wake = async {
            // BlueZ keeps this waiting while it's busy with other devices.
            let _waking =
                self.radio.wake().await.map_err(
                    |e| tracing::warn!(error = %e, "can't wake Apple devices over Bluetooth"),
                );
            std::future::pending().await
        };
        tokio::select! {
            done = work => done,
            never = wake => never,
        }
    }

    async fn scan(&self) -> io::Result<()> {
        let link = self.link().await?;
        self.found.lock().unwrap().clear();
        self.awake(self.look(&link, LOOK_FOR, |_| false)).await;
        tokio::spawn(async move {
            tokio::time::sleep(LINGER).await;
            drop(link);
        });
        Ok(())
    }

    fn start_send(self: &Arc<Self>, to: Device, paths: Vec<PathBuf>) -> Result<TransferId> {
        let bad = |e: String| IpcError::InvalidParams(e);
        let paths = paths
            .into_iter()
            .map(std::path::absolute)
            .collect::<io::Result<Vec<_>>>()
            .map_err(|e| bad(e.to_string()))?;
        let mut walk = Walk::new(&paths).map_err(|e| bad(e.to_string()))?;
        let all = walk.rest().map_err(|e| bad(e.to_string()))?;
        // It's sent as it is or not at all.
        if let Some(why) = walk.passed.told() {
            return Err(bad(why));
        }
        let files = all
            .into_iter()
            .zip(0..)
            .map(|((entry, path), i)| FileSummary {
                mtime: entry.mtime,
                destination: Some(path),
                ..file(i, &entry.path, entry.size)
            });
        let files: Vec<_> = files.collect();
        if files.is_empty() {
            return Err(bad("nothing to send".into()));
        }
        let id = TransferId::random();
        let (again, name) = ((to.id.clone(), paths.clone()), &to.name);
        let mut stop = self.ledger.sending(id, name, Some(name), files, again);
        let me = self.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                sent = me.awake(me.push(id, &to, paths)) => match sent {
                    Ok(true) => Status::Completed,
                    Ok(false) => Status::Rejected { reason: "Declined".into() },
                    Err(e) => broken(e.to_string()),
                },
                _ = stop.changed() => cancelled(),
            };
            if status == Status::Completed {
                me.ledger.update(id, |s| {
                    s.bytes_done = s.bytes_total;
                    for f in &mut s.files {
                        f.bytes_done = f.size;
                        f.complete = true;
                    }
                });
            }
            me.ledger.finish(id, status);
        });
        Ok(id)
    }

    /// Whether they were accepted; they've arrived if so.
    async fn push(&self, id: TransferId, to: &Device, paths: Vec<PathBuf>) -> io::Result<bool> {
        let mut items: Vec<(String, PathBuf)> = Vec::new();
        for path in paths {
            // Checked when the paths were collected.
            let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
            let mut unique = file.to_string();
            for i in 2.. {
                if items.iter().all(|(n, _)| *n != unique) {
                    break;
                }
                unique = format!("{i} {file}");
            }
            items.push((unique, path));
        }
        let link = self.link().await?;
        let listed = self.found.lock().unwrap().clone();
        let there = self
            .look(&link, REACH_WITHIN, |d| meant(to, &listed, d))
            .await
            .ok_or_else(|| {
                let name = &to.name;
                io::Error::other(format!(
                    "{name} didn't answer. Unlock it, and set AirDrop to Everyone for 10 Minutes."
                ))
            })?;
        let name_here = self.settings.lock().unwrap().name.clone();
        let mut last = Instant::now();
        let mut accepted = false;
        send::send(there, &name_here, items, |thousandths| {
            if !accepted {
                accepted = true;
                self.ledger.update(id, |s| s.status = Status::Active);
            }
            let total = self.ledger.get(id).map_or(0, |s| s.bytes_total);
            let done = u128::from(total) * u128::from(thousandths) / 1000;
            self.ledger.progress(id, done as u64, &mut last, false);
        })
        .await
    }

    // ---- what the user sees -------------------------------------------------

    fn always(&self) -> bool {
        self.data.join(ALWAYS).exists()
    }

    /// What the radio service said, at most a moment ago: views are asked for
    /// often, and each question starts the service.
    async fn probe(&self) -> Probe {
        let mut last = self.probed.lock().await;
        match &*last {
            Some((at, probe)) if at.elapsed() < PROBE_EVERY => probe.clone(),
            _ => {
                let probe = self.radio.probe().await;
                *last = Some((Instant::now(), probe.clone()));
                probe
            }
        }
    }

    async fn show(&self) -> View {
        let probe = self.probe().await;
        let always = self.always();
        let visible_for = self.visible_for();
        let state = self.state.lock().unwrap();
        let action = |id: &str, title: &str, detail: String| Action {
            id: id.into(),
            title: title.into(),
            detail,
            ..Action::default()
        };
        // While it's up the radio is in use, whatever a probe makes of it.
        let problem = probe.problem.filter(|_| !state.receiving);
        let mut actions = Vec::new();
        // FileShare itself offers to set up what isn't there at all.
        if probe
            .version
            .is_some_and(|v| v != env!("CARGO_PKG_VERSION"))
        {
            let detail = "Updates its helper. Asks for your password.".into();
            actions.push(Action {
                busy: state.setting_up,
                ..action(SETUP, "Finish the update", detail)
            });
        }
        if problem.is_none() {
            actions.push(Action {
                busy: state.looking,
                ..match state.looking {
                    true => action(
                        LOOK,
                        "Looking for Apple devices…",
                        "This takes 20 seconds.".into(),
                    ),
                    false => action(
                        LOOK,
                        "Look for Apple devices",
                        "iPhones, iPads and Macs set to Everyone for 10 Minutes".into(),
                    ),
                }
            });
            actions.extend(match visible_for {
                Some(left) if state.receiving => {
                    let left = left.div_ceil(60);
                    let detail = format!("Apple devices see this computer for {left} more min");
                    Some(action(RECEIVE, "Stop receiving", detail))
                }
                Some(_) => {
                    let detail = state
                        .problem
                        .clone()
                        .unwrap_or_else(|| "Turning on…".into());
                    Some(Action {
                        busy: state.problem.is_none(),
                        ..action(RECEIVE, "Stop receiving", detail)
                    })
                }
                None if always => None,
                None => {
                    let detail = "Lets Apple devices nearby send here".into();
                    Some(action(RECEIVE, "Receive for 10 minutes", detail))
                }
            });
        }
        let detail = match &state.problem {
            Some(problem) if always => problem.clone(),
            _ => "iPhones, iPads and Macs nearby see this computer's name in AirDrop. You're asked before anything is saved.".into(),
        };
        actions.push(Action {
            on: Some(always),
            settings: true,
            ..action(ALWAYS, "Always receive from Apple devices", detail)
        });
        let elsewhere = probe.channel.filter(|c| !probe.visits && !AWDL.contains(c));
        View {
            note: state.note.clone().or(elsewhere.map(|c| {
                format!("This Wi-Fi is on channel {c}, where only Apple devices on the same channel can be reached. All can on channel 6, 44 or 149.")
            })),
            problem,
            people: self.found.lock().unwrap().iter().map(person).collect(),
            actions,
        }
    }

    fn start_looking(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap();
            if std::mem::replace(&mut state.looking, true) {
                return;
            }
            state.note = None;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let note = match me.scan().await {
                Err(e) => Some(e.to_string()),
                Ok(()) if me.found.lock().unwrap().is_empty() => Some("No Apple devices were found. Unlock the iPhone and set AirDrop to Everyone for 10 Minutes.".into()),
                Ok(()) => None,
            };
            let mut state = me.state.lock().unwrap();
            state.looking = false;
            state.note = note;
        });
    }

    /// Have FileShare run `setup.sh` as root, once the user has given their
    /// password.
    fn start_setup(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap();
            if std::mem::replace(&mut state.setting_up, true) {
                return;
            }
            state.note = None;
        }
        let me = self.clone();
        tokio::spawn(async move {
            let note = set_up().await.unwrap_or_else(|e| Some(e.to_string()));
            *me.probed.lock().await = None;
            let mut state = me.state.lock().unwrap();
            state.setting_up = false;
            state.note = note;
            me.changed.notify_one();
        });
    }
}

/// What it couldn't do, if anything.
async fn set_up() -> io::Result<Option<String>> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(open(&Open::Setup).await?).lines();
    let (mut note, mut last) = (None, String::new());
    while let Some(line) = lines.next_line().await? {
        if let Some(n) = line.strip_prefix("NOTE: ") {
            note = Some(n.to_string());
        }
        last = line;
    }
    let failed: Option<String> = serde_json::from_str(&last)?;
    Ok(failed.or(note))
}

fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

/// People type a straight apostrophe where the iPhone has a curly one.
fn same_name(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.trim().replace(['‘', '’'], "'").to_lowercase();
    plain(a) == plain(b)
}

fn by_name(name: &str) -> Device {
    Device {
        id: name.into(),
        name: name.into(),
        model: None,
    }
}

/// Whether `d` is the one `to` was chosen for: a device from the list, or just
/// a name, which is then its id as well. It may have a new address by now, but
/// whoever is `listed` under another one is someone else.
fn meant(to: &Device, listed: &[Device], d: &Device) -> bool {
    let another = to.id != to.name && listed.iter().any(|l| l.id == d.id);
    d.id == to.id || same_name(&d.name, &to.name) && !another
}

#[async_trait]
impl TransferBridge for AirDrop {
    fn name(&self) -> &'static str {
        "AirDrop"
    }

    fn handles(&self, to: &str) -> bool {
        to.to_ascii_lowercase().starts_with(SCHEME)
    }

    fn owns(&self, id: TransferId) -> bool {
        self.ledger.owns(id)
    }

    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.ledger.subscribe()
    }

    async fn list(&self) -> Result<Vec<TransferSummary>> {
        Ok(self.ledger.list())
    }

    async fn get(&self, id: TransferId) -> Result<TransferSummary> {
        self.ledger.get(id)
    }

    async fn send(&self, to: String, paths: Vec<PathBuf>) -> Result<TransferId> {
        let to = to.get(SCHEME.len()..).unwrap_or("").trim();
        if to.is_empty() {
            return Err(IpcError::InvalidParams(
                "Say who to send to: airdrop:// and the device's name.".into(),
            ));
        }
        let listed = self
            .found
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.id == to)
            .cloned();
        self.me()?
            .start_send(listed.unwrap_or_else(|| by_name(to)), paths)
    }

    async fn accept(&self, id: TransferId, dest: Option<PathBuf>) -> Result<()> {
        self.ledger.decide(id, Decision::Accept(dest))
    }

    async fn reject(&self, id: TransferId) -> Result<()> {
        self.ledger.decide(id, Decision::Reject)
    }

    async fn cancel(&self, id: TransferId) -> Result<()> {
        self.ledger.cancel(id)
    }

    async fn remove(&self, id: TransferId) -> Result<()> {
        self.ledger.remove(id)
    }

    async fn retry(&self, id: TransferId) -> Result<TransferId> {
        let name = self.ledger.get(id)?.peer_name;
        let (to, paths) = self.ledger.resend(id)?;
        let mut device = by_name(&name.unwrap_or_else(|| to.clone()));
        device.id = to;
        let new = self.me()?.start_send(device, paths)?;
        self.ledger.remove(id)?;
        Ok(new)
    }
}

#[async_trait]
impl Guest for AirDrop {
    fn configure(&self, settings: ModuleSettings) {
        *self.settings.lock().unwrap() = settings;
    }

    async fn view(&self) -> View {
        self.show().await
    }

    async fn act(&self, Act { action, on, .. }: Act) -> Result<()> {
        match action.as_str() {
            LOOK => self.me()?.start_looking(),
            SETUP => self.me()?.start_setup(),
            RECEIVE => {
                let on = on.unwrap_or(self.visible_for().is_none());
                let until = Instant::now() + VISIBLE_FOR;
                self.state.lock().unwrap().visible_until = on.then_some(until);
            }
            ALWAYS => {
                let file = self.data.join(ALWAYS);
                match on.unwrap_or(!file.exists()) {
                    true => std::fs::write(file, "")?,
                    false if file.exists() => std::fs::remove_file(file)?,
                    false => {}
                }
            }
            other => {
                return Err(IpcError::InvalidParams(format!(
                    "AirDrop has no {other:?}."
                )))
            }
        }
        self.changed.notify_one();
        Ok(())
    }
}

#[cfg(test)]
mod tests;
