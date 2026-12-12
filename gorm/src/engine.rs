//! The BlueZ engine: a background thread owning a tokio runtime + `bluer`
//! session. It polls the adapter on a tick and streams `Fact`s to the TUI, and
//! takes `Cmd`s back (connect, pair, trust, …). This is the bidirectional shape
//! heimdall's one-way discovery engine doesn't need.
//!
//! Why polling rather than pure event subscription: BlueZ device counts are
//! small and a manual picker doesn't need sub-second latency, so a periodic
//! re-read is simpler and robust. Discovery, when on, is kept alive by *holding*
//! the stream `bluer::Adapter::discover_devices` returns (its drop stops the
//! scan). The stream is still drained — its events are discarded, the next poll
//! picks up new devices — because its *end* is the only signal that BlueZ
//! stopped discovering (adapter reset, suspend/resume), and an unread stream
//! queues events without bound.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use bluer::UuidExt;
use futures_core::Stream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::device::{BtDevice, Cmd, Fact, Prompt, PromptKind};
use crate::oui::Vendors;

/// How often we re-read the adapter's devices.
const POLL: Duration = Duration::from_millis(1000);

/// The single in-flight agent reply channel (pairing is sequential, so one
/// slot suffices), tagged with its prompt id. `None` text rejects; `Some(text)`
/// accepts with the entered passkey/PIN (empty for a yes/no confirmation).
type ReplySlot = Arc<Mutex<Option<(u64, oneshot::Sender<Option<String>>)>>>;

/// Devices with a gorm-initiated connect/pair in flight (address → count).
/// The agent only serves requests for these: gorm is the session's default
/// agent while it is open, so without this gate any nearby device could raise
/// a pairing prompt — or have its services authorized — unasked.
type Wanted = Arc<Mutex<HashMap<bluer::Address, usize>>>;

/// Lock a std mutex, ignoring poisoning (the guarded data stays valid: every
/// critical section here is a single insert/remove/take). Never held across
/// an `.await`.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Removes its address from [`Wanted`] when the action's task ends, however it
/// ends.
struct WantedGuard {
    wanted: Wanted,
    address: bluer::Address,
}

impl WantedGuard {
    fn new(wanted: &Wanted, address: bluer::Address) -> Self {
        *lock(wanted).entry(address).or_insert(0) += 1;
        Self {
            wanted: wanted.clone(),
            address,
        }
    }
}

impl Drop for WantedGuard {
    fn drop(&mut self) {
        let mut wanted = lock(&self.wanted);
        if let Some(n) = wanted.get_mut(&self.address) {
            *n -= 1;
            if *n == 0 {
                wanted.remove(&self.address);
            }
        }
    }
}

/// Handles back to the running engine: `facts` to drain, `cmds` to drive it.
pub struct Engine {
    pub facts: UnboundedReceiver<Fact>,
    pub cmds: UnboundedSender<Cmd>,
}

/// Spawn the engine on its own thread + tokio runtime. It runs until the `cmds`
/// sender is dropped (the TUI quitting) or BlueZ errors fatally.
pub fn spawn() -> Engine {
    let (fact_tx, fact_rx) = mpsc::unbounded_channel::<Fact>();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();

    std::thread::Builder::new()
        .name("gorm-bluez".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            else {
                let _ = fact_tx.send(Fact::Fatal("could not start tokio runtime".into()));
                return;
            };
            rt.block_on(async move {
                if let Err(e) = run(&fact_tx, cmd_rx).await {
                    // `{e:#}` keeps the cause chain (the BlueZ error), not just the
                    // outer context.
                    let _ = fact_tx.send(Fact::Fatal(format!("{e:#}")));
                }
            });
        })
        .expect("spawn gorm-bluez thread");

    Engine {
        facts: fact_rx,
        cmds: cmd_tx,
    }
}

async fn run(fact_tx: &UnboundedSender<Fact>, mut cmd_rx: UnboundedReceiver<Cmd>) -> Result<()> {
    let session = bluer::Session::new()
        .await
        .context("connect to BlueZ over D-Bus")?;
    let adapter = ready_adapter(&session).await?;
    let _ = fact_tx.send(Fact::Adapter {
        name: adapter.name().to_string(),
    });

    // Load the OUI database once (vendor lookups by MAC); cheap to skip if it
    // can't be loaded.
    let vendors = Vendors::load();

    // Register our pairing agent so passkey/confirmation requests surface in
    // the TUI. The handle must stay alive for the agent to remain registered.
    let reply_slot: ReplySlot = Arc::new(Mutex::new(None));
    let wanted: Wanted = Arc::new(Mutex::new(HashMap::new()));
    let _agent = session
        .register_agent(build_agent(AgentCtx {
            fact_tx: fact_tx.clone(),
            slot: reply_slot.clone(),
            wanted: wanted.clone(),
            next_id: Arc::new(AtomicU64::new(1)),
            adapter: adapter.clone(),
        }))
        .await
        .context("register pairing agent")?;

    // Discovery is always on while the picker is open (no user-facing toggle).
    // Holding the stream keeps it alive; dropping it stops it.
    let mut discovery: Option<Discovery> = start_discovery(&adapter).await;
    // Count of in-flight connect/pair/… actions. Discovery is paused while any
    // is running — concurrent discovery makes connecting/pairing flaky — and
    // resumes (next tick) once the count hits zero. The user never manages it.
    let inflight = Arc::new(AtomicUsize::new(0));
    let mut ticker = tokio::time::interval(POLL);
    // A slow poll must not be followed by a burst of catch-up polls.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Problems that would otherwise only be logged — and under the picker no
    // log is visible. Each is reported once when it starts, not every second.
    let mut discovery_problem = Problem::default();
    let mut listing_problem = Problem::default();
    if discovery.is_none() {
        discovery_problem.report(
            fact_tx,
            "discovery unavailable — showing known devices only",
        );
    }

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                // TUI dropped the sender → quit the engine.
                None => break,
                // Route a user's answer to the waiting agent callback — only if
                // that exact prompt is still the one waiting. An answer to a
                // prompt that has since closed is dropped, never redirected.
                Some(Cmd::AnswerPrompt(id, reply)) => {
                    let tx = {
                        let mut slot = lock(&reply_slot);
                        match slot.as_ref() {
                            Some((pending, _)) if *pending == id => slot.take().map(|(_, tx)| tx),
                            _ => None,
                        }
                    };
                    if let Some(tx) = tx {
                        let _ = tx.send(reply);
                    }
                }
                // Connect/pair can take seconds (pairing waits on the user), so
                // run each action off the poll loop on its own task; it reports
                // back via ActionResult and the next tick reflects the new state.
                Some(action) => {
                    // Connecting or pairing is the user choosing this device:
                    // for as long as the action runs, the agent may prompt for
                    // it and authorize its services.
                    let solicits = matches!(action, Cmd::Connect(_) | Cmd::Pair(_));
                    if let Some((address, verb, fut)) = action_for(&adapter, action) {
                        // Pause discovery for the duration of the action.
                        discovery = None;
                        inflight.fetch_add(1, Ordering::SeqCst);
                        let tx = fact_tx.clone();
                        let inflight = inflight.clone();
                        let wanted_guard = address
                            .parse()
                            .ok()
                            .filter(|_| solicits)
                            .map(|a| WantedGuard::new(&wanted, a));
                        tokio::spawn(async move {
                            let error = fut.await.err().map(|e| e.to_string());
                            drop(wanted_guard);
                            inflight.fetch_sub(1, Ordering::SeqCst);
                            let _ = tx.send(Fact::ActionResult { address, verb, error });
                        });
                    }
                }
            },
            // Drain discovery events (the snapshot poll is what reads devices).
            // The stream ending means BlueZ stopped discovering behind our
            // back: clear it so the next tick starts a fresh session.
            ended = discovery_ended(&mut discovery) => {
                if ended {
                    discovery = None;
                }
            }
            _ = ticker.tick() => {
                // Resume discovery once nothing is acting on the adapter.
                if discovery.is_none() && inflight.load(Ordering::SeqCst) == 0 {
                    discovery = start_discovery(&adapter).await;
                    match discovery {
                        Some(_) => discovery_problem.clear(),
                        None => discovery_problem.report(
                            fact_tx,
                            "discovery unavailable — showing known devices only",
                        ),
                    }
                }
                match read_all(&adapter, vendors.as_ref()).await {
                    Ok(devices) => {
                        listing_problem.clear();
                        if fact_tx.send(Fact::Snapshot(devices)).is_err() {
                            break; // TUI gone
                        }
                    }
                    // Keep the last good snapshot on screen, but say it is stale.
                    Err(e) => listing_problem
                        .report(fact_tx, &format!("cannot read devices from BlueZ: {e}")),
                }
            }
        }
    }
    Ok(())
}

/// Begin a discovery session; the returned guard keeps it running until
/// dropped. `None` (logged) if BlueZ refuses — the picker still shows known
/// devices, just won't surface new ones until the next attempt.
async fn start_discovery(adapter: &bluer::Adapter) -> Option<Discovery> {
    match adapter.discover_devices().await {
        Ok(stream) => Some(Box::pin(stream)),
        Err(e) => {
            warn!(error = %e, "start discovery");
            None
        }
    }
}

/// De-duplicates a recurring problem report: `report` sends the message only
/// when it differs from the last one sent, `clear` re-arms it.
#[derive(Default)]
struct Problem(Option<String>);

impl Problem {
    fn report(&mut self, fact_tx: &UnboundedSender<Fact>, message: &str) {
        if self.0.as_deref() != Some(message) {
            let _ = fact_tx.send(Fact::Error(message.to_string()));
            self.0 = Some(message.to_string());
        }
    }

    fn clear(&mut self) {
        self.0 = None;
    }
}

/// A running discovery session: the event stream whose lifetime *is* the scan.
type Discovery = Pin<Box<dyn Stream<Item = bluer::AdapterEvent>>>;

/// Consume one discovery event. Resolves `true` when the stream has ended,
/// `false` after an ordinary event; never resolves while discovery is off, so
/// it is inert as a `select!` arm then. Cancel-safe: an event is only taken
/// inside a completed poll.
async fn discovery_ended(discovery: &mut Option<Discovery>) -> bool {
    match discovery {
        Some(stream) => std::future::poll_fn(|cx| stream.as_mut().poll_next(cx))
            .await
            .is_none(),
        None => std::future::pending().await,
    }
}

type ActionFut = std::pin::Pin<Box<dyn Future<Output = bluer::Result<()>> + Send>>;

/// Resolve an action `Cmd` to (address, status verb, the BlueZ call to run).
/// `None` for non-device commands or an unparseable/unknown address.
fn action_for(adapter: &bluer::Adapter, cmd: Cmd) -> Option<(String, &'static str, ActionFut)> {
    let (address, verb): (String, &'static str) = match &cmd {
        Cmd::AnswerPrompt(..) => return None,
        Cmd::Connect(a) => (a.clone(), "connect"),
        Cmd::Disconnect(a) => (a.clone(), "disconnect"),
        Cmd::SetTrusted(a, true) => (a.clone(), "trust"),
        Cmd::SetTrusted(a, false) => (a.clone(), "untrust"),
        Cmd::SetBlocked(a, true) => (a.clone(), "block"),
        Cmd::SetBlocked(a, false) => (a.clone(), "unblock"),
        Cmd::Pair(a) => (a.clone(), "pair"),
        Cmd::Unpair(a) => (a.clone(), "unpair"),
    };
    let parsed: bluer::Address = address.parse().ok()?;
    let fut: ActionFut = match cmd {
        Cmd::Connect(_) => {
            let dev = adapter.device(parsed).ok()?;
            Box::pin(async move { dev.connect().await })
        }
        Cmd::Disconnect(_) => {
            let dev = adapter.device(parsed).ok()?;
            Box::pin(async move { dev.disconnect().await })
        }
        Cmd::SetTrusted(_, v) => {
            let dev = adapter.device(parsed).ok()?;
            Box::pin(async move { dev.set_trusted(v).await })
        }
        Cmd::SetBlocked(_, v) => {
            let dev = adapter.device(parsed).ok()?;
            Box::pin(async move { dev.set_blocked(v).await })
        }
        Cmd::Pair(_) => {
            let dev = adapter.device(parsed).ok()?;
            Box::pin(async move { dev.pair().await })
        }
        // Forget is an adapter operation, not a device one.
        Cmd::Unpair(_) => {
            let ad = adapter.clone();
            Box::pin(async move { ad.remove_device(parsed).await })
        }
        Cmd::AnswerPrompt(..) => return None,
    };
    Some((address, verb, fut))
}

/// Everything the agent callbacks share.
#[derive(Clone)]
struct AgentCtx {
    fact_tx: UnboundedSender<Fact>,
    slot: ReplySlot,
    wanted: Wanted,
    next_id: Arc<AtomicU64>,
    adapter: bluer::Adapter,
}

impl AgentCtx {
    /// Did the user ask gorm to connect/pair this device, and is that still
    /// in flight?
    fn is_wanted(&self, device: bluer::Address) -> bool {
        lock(&self.wanted).contains_key(&device)
    }

    /// Refuse a request for a device the user didn't choose, telling them how
    /// to pair it deliberately. Always returns `false` for use in a guard.
    fn refuse_unsolicited(&self, device: bluer::Address) -> bool {
        let _ = self.fact_tx.send(Fact::Error(format!(
            "rejected pairing request from {device} — select it and press M-p to pair"
        )));
        false
    }

    /// `true` if the request is for a device with a gorm-initiated action in
    /// flight; otherwise reports the refusal and returns `false`.
    fn solicited(&self, device: bluer::Address) -> bool {
        self.is_wanted(device) || self.refuse_unsolicited(device)
    }
}

/// Build the pairing agent. Each request that needs the user sends an
/// `AgentPrompt` fact and waits for the answer routed back through the reply
/// slot (fulfilled by the `AnswerPrompt` command).
///
/// `request_default` makes us the session's default agent, which is what lets
/// a pairing triggered by a plain connect reach us (and there is often no
/// other agent on a bare sway desktop). The price is that *every* incoming
/// request reaches us too, so each handler first checks the request is for a
/// device the user is acting on ([`Wanted`]) and rejects it otherwise.
fn build_agent(ctx: AgentCtx) -> bluer::agent::Agent {
    use bluer::agent::{
        Agent, AuthorizeService, DisplayPasskey, ReqError, RequestConfirmation, RequestPasskey,
        RequestPinCode,
    };

    Agent {
        request_default: true,
        // Numeric comparison ("does 123456 match the device?") — yes/no.
        request_confirmation: Some(Box::new({
            let ctx = ctx.clone();
            move |req: RequestConfirmation| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    let msg = format!(
                        "pair {}? passkey {:06} — Enter confirm · Esc reject",
                        req.device, req.passkey
                    );
                    match prompt(&ctx, req.device, PromptKind::Confirm, msg).await {
                        Some(_) => Ok(()),
                        None => Err(ReqError::Rejected),
                    }
                })
            }
        })),
        // The user types a passkey shown on the device (keyboards).
        request_passkey: Some(Box::new({
            let ctx = ctx.clone();
            move |req: RequestPasskey| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    let msg = format!("pair {} — type passkey · Enter · Esc reject", req.device);
                    match prompt(&ctx, req.device, PromptKind::Passkey, msg).await {
                        Some(s) => s.trim().parse::<u32>().map_err(|_| ReqError::Rejected),
                        None => Err(ReqError::Rejected),
                    }
                })
            }
        })),
        // Legacy PIN entry.
        request_pin_code: Some(Box::new({
            let ctx = ctx.clone();
            move |req: RequestPinCode| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    let msg = format!("pair {} — type PIN · Enter · Esc reject", req.device);
                    match prompt(&ctx, req.device, PromptKind::Pin, msg).await {
                        Some(s) => Ok(s),
                        None => Err(ReqError::Rejected),
                    }
                })
            }
        })),
        // Device shows a code we display; nothing to answer.
        display_passkey: Some(Box::new({
            let ctx = ctx.clone();
            move |req: DisplayPasskey| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    if !ctx.solicited(req.device) {
                        return Err(ReqError::Rejected);
                    }
                    let _ = ctx.fact_tx.send(Fact::AgentPrompt(Prompt {
                        id: ctx.next_id.fetch_add(1, Ordering::Relaxed),
                        address: req.device.to_string(),
                        kind: PromptKind::Display,
                        message: format!("enter {:06} on {}", req.passkey, req.device),
                    }));
                    Ok(())
                })
            }
        })),
        // Service authorization (BlueZ only asks for devices that aren't
        // trusted). Allow it for a device the user is connecting/pairing right
        // now, or one already bonded; anything else is a stranger and is
        // refused rather than silently let in.
        authorize_service: Some(Box::new({
            let ctx = ctx.clone();
            move |req: AuthorizeService| {
                let ctx = ctx.clone();
                Box::pin(async move {
                    if ctx.is_wanted(req.device) {
                        return Ok(());
                    }
                    let paired = match ctx.adapter.device(req.device) {
                        Ok(dev) => dev.is_paired().await.unwrap_or(false),
                        Err(_) => false,
                    };
                    if paired {
                        Ok(())
                    } else {
                        let _ = ctx.fact_tx.send(Fact::Error(format!(
                            "rejected service connection from unpaired {}",
                            req.device
                        )));
                        Err(ReqError::Rejected)
                    }
                })
            }
        })),
        ..Default::default()
    }
}

/// Clears the reply slot and tells the TUI the prompt is over when the agent
/// request ends — including when bluer *drops* the request future because
/// BlueZ cancelled it or it timed out, which is the case no other code path
/// would notice.
struct PromptGuard {
    id: u64,
    slot: ReplySlot,
    fact_tx: UnboundedSender<Fact>,
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        let mut slot = lock(&self.slot);
        if slot.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *slot = None;
        }
        drop(slot);
        let _ = self.fact_tx.send(Fact::PromptClosed(self.id));
    }
}

/// Stash a one-shot reply channel in the slot, send the prompt to the TUI, and
/// await the user's answer. `None` if rejected, unsolicited, another prompt is
/// already waiting, or the TUI went away.
async fn prompt(
    ctx: &AgentCtx,
    device: bluer::Address,
    kind: PromptKind,
    message: String,
) -> Option<String> {
    if !ctx.solicited(device) {
        return None;
    }
    let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    {
        let mut slot = lock(&ctx.slot);
        // One prompt at a time. Refusing the newcomer (rather than replacing
        // the pending one) keeps the prompt on screen and its reply channel in
        // step; a cancelled prompt frees the slot through its guard.
        if slot.is_some() {
            return None;
        }
        *slot = Some((id, tx));
    }
    let _guard = PromptGuard {
        id,
        slot: ctx.slot.clone(),
        fact_tx: ctx.fact_tx.clone(),
    };
    let _ = ctx.fact_tx.send(Fact::AgentPrompt(Prompt {
        id,
        address: device.to_string(),
        kind,
        message,
    }));
    rx.await.ok().flatten()
}

/// Open the default adapter, powering it on if it's off (the launch behaviour
/// the TUI relies on). Restoring a previously-off adapter on exit is M4.
async fn ready_adapter(session: &bluer::Session) -> Result<bluer::Adapter> {
    let adapter = session
        .default_adapter()
        .await
        .context("no default Bluetooth adapter (is bluetoothd running?)")?;
    if !adapter.is_powered().await.context("read adapter power")? {
        adapter
            .set_powered(true)
            .await
            .context("power on adapter")?;
    }
    Ok(adapter)
}

/// Read every device the adapter knows into our model. Per-device property
/// reads that fail are treated as "unknown" rather than aborting the snapshot;
/// failing to list the devices at all is an error, so the caller can tell
/// "BlueZ knows no devices" from "BlueZ didn't answer".
pub async fn read_all(
    adapter: &bluer::Adapter,
    vendors: Option<&Vendors>,
) -> bluer::Result<Vec<BtDevice>> {
    let mut devices = Vec::new();
    let addrs = adapter.device_addresses().await?;
    for addr in addrs {
        let Ok(dev) = adapter.device(addr) else {
            continue;
        };
        let addr_str = addr.to_string();
        // BlueZ defaults a nameless device's alias to its dashed address
        // (e.g. `6B-73-4B-81-C5-59`); treat that as "no name" so the ranking
        // can tell identifiable devices from anonymous beacons and the NAME
        // column doesn't just echo the address.
        let name = match dev.alias().await {
            Ok(a) if !a.is_empty() && a != addr_str.replace(':', "-") => Some(a),
            _ => dev.name().await.ok().flatten(),
        };
        let vendor = vendors.and_then(|v| v.lookup(&addr_str));
        // Advertised service-class UUIDs → the capabilities we surface. BlueZ
        // hands back full 128-bit UUIDs; keep the ones in the Bluetooth base
        // range as their 16-bit short form and let `Profile` map the known ones.
        let short_uuids: Vec<u16> = dev
            .uuids()
            .await
            .ok()
            .flatten()
            .into_iter()
            .flatten()
            .filter_map(|u| u.as_u16())
            .collect();
        devices.push(BtDevice {
            address: addr_str,
            name,
            paired: dev.is_paired().await.unwrap_or(false),
            connected: dev.is_connected().await.unwrap_or(false),
            trusted: dev.is_trusted().await.unwrap_or(false),
            blocked: dev.is_blocked().await.unwrap_or(false),
            rssi: dev.rssi().await.ok().flatten(),
            icon: dev.icon().await.ok().flatten(),
            vendor,
            battery: dev.battery_percentage().await.ok().flatten(),
            profiles: crate::device::Profile::from_uuids(&short_uuids),
        });
    }
    Ok(devices)
}

/// One-shot snapshot for `gorm scan` — powers the adapter on, then reads once.
pub async fn scan_once() -> Result<Vec<BtDevice>> {
    let session = bluer::Session::new()
        .await
        .context("connect to BlueZ over D-Bus")?;
    let adapter = ready_adapter(&session).await?;
    let vendors = Vendors::load();
    read_all(&adapter, vendors.as_ref())
        .await
        .context("list devices")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(last: u8) -> bluer::Address {
        bluer::Address::new([0, 1, 2, 3, 4, last])
    }

    #[test]
    fn wanted_guard_counts_overlapping_actions() {
        let wanted: Wanted = Arc::new(Mutex::new(HashMap::new()));
        let connect = WantedGuard::new(&wanted, addr(1));
        let pair = WantedGuard::new(&wanted, addr(1));
        assert!(lock(&wanted).contains_key(&addr(1)));
        assert!(!lock(&wanted).contains_key(&addr(2)));
        // The device stays wanted until *both* actions have finished.
        drop(connect);
        assert!(lock(&wanted).contains_key(&addr(1)));
        drop(pair);
        assert!(lock(&wanted).is_empty());
    }

    #[test]
    fn prompt_guard_frees_only_its_own_slot_and_reports_closure() {
        let (fact_tx, mut facts) = mpsc::unbounded_channel::<Fact>();
        let slot: ReplySlot = Arc::new(Mutex::new(None));

        // Its own prompt is pending: dropping the guard frees the slot.
        let (tx, _rx) = oneshot::channel();
        *lock(&slot) = Some((7, tx));
        drop(PromptGuard {
            id: 7,
            slot: slot.clone(),
            fact_tx: fact_tx.clone(),
        });
        assert!(lock(&slot).is_none());
        assert!(matches!(facts.try_recv(), Ok(Fact::PromptClosed(7))));

        // A different prompt is pending: it must be left alone.
        let (tx, _rx) = oneshot::channel();
        *lock(&slot) = Some((8, tx));
        drop(PromptGuard {
            id: 7,
            slot: slot.clone(),
            fact_tx,
        });
        assert!(lock(&slot).as_ref().is_some_and(|(id, _)| *id == 8));
    }
}
