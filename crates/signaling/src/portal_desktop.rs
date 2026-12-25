//! The enzimOS desktop through its RemoteDesktop portal. The compositor hands
//! screen contents and input to the portal only, and the portal asks the
//! person at the computer first.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::sync::Mutex;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::desktop_input::InputEvent;
use crate::second_display::DisplayEvent;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const LONG_PRESS: Duration = Duration::from_millis(500);
/// Screen pixels a finger may wander before a tap becomes a drag.
const TAP_SLOP: f64 = 8.0;
const REPLY: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(120);
/// An input-only approval ends after this long without input.
const IDLE_CLOSE: Duration = Duration::from_secs(15 * 60);

pub const WAITING: &str = "Choose Allow on your computer";
pub const ENDED: &str = "Sharing was ended on the computer";
const REFUSED: &str = "Control was not allowed on the computer";

type Options<'a> = HashMap<&'a str, Value<'a>>;
type Fields = HashMap<String, OwnedValue>;

/// Only one question is open on the computer at a time. Hold this while opening
/// a [`PortalDesktop`].
pub async fn question() -> tokio::sync::MutexGuard<'static, ()> {
    static QUESTION: Mutex<()> = Mutex::const_new(());
    QUESTION.lock().await
}

pub fn supported() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|name| name.eq_ignore_ascii_case("enzimos"))
}

#[derive(Debug, Clone, Copy)]
pub struct Screen {
    pub node: u32,
    pub serial: u64,
    pub width: u32,
    pub height: u32,
}

/// The portal has a pointer and no touch: a tap clicks, a long press opens the
/// menu, and a moving finger drags.
struct Finger {
    down: (f64, f64),
    since: Instant,
    dragging: bool,
}

impl Finger {
    fn left(&self, at: (f64, f64)) -> bool {
        (at.0 - self.down.0).hypot(at.1 - self.down.1) > TAP_SLOP
    }
}

pub struct PortalDesktop {
    connection: zbus::Connection,
    remote: zbus::Proxy<'static>,
    session: OwnedObjectPath,
    pub screen: Option<Screen>,
    finger: Mutex<Option<Finger>>,
    /// Set once the session is over: `true` when the computer ended it.
    over: tokio::sync::watch::Sender<Option<bool>>,
}

impl PortalDesktop {
    /// Ask for keyboard and pointer, and for a screen when `screen` is set.
    pub async fn open(screen: bool) -> Result<Self, String> {
        let connection = zbus::Connection::session().await.map_err(text)?;
        let registry = zbus::Proxy::new(&connection, PORTAL, PATH, "org.freedesktop.host.portal.Registry").await.map_err(text)?;
        let _ = registry.call_method("Register", &("dev.enzim.PhoneLink", Options::new())).await;
        let remote = zbus::Proxy::new(&connection, PORTAL, PATH, REMOTE).await.map_err(text)?;
        let created = request(&connection, REPLY, |mut options| {
            options.insert("session_handle_token", Value::from("phone_link"));
            let remote = &remote;
            async move { remote.call("CreateSession", &(options,)).await }
        })
        .await?;
        let session = created
            .get("session_handle")
            .and_then(|value| String::try_from(value.clone()).ok())
            .and_then(|path| OwnedObjectPath::try_from(path).ok())
            .ok_or("the desktop portal returned no session")?;
        request(&connection, REPLY, |mut options| {
            options.insert("types", Value::from(3u32));
            let (remote, session) = (&remote, &session);
            async move { remote.call("SelectDevices", &(session, options)).await }
        })
        .await?;
        if screen {
            let cast = zbus::Proxy::new(&connection, PORTAL, PATH, CAST).await.map_err(text)?;
            request(&connection, ANSWER, |mut options| {
                options.insert("types", Value::from(1u32));
                options.insert("cursor_mode", Value::from(2u32));
                let (cast, session) = (&cast, &session);
                async move { cast.call("SelectSources", &(session, options)).await }
            })
            .await?;
        }
        let started = request(&connection, ANSWER, |options| {
            let (remote, session) = (&remote, &session);
            async move { remote.call("Start", &(session, "", options)).await }
        })
        .await?;
        let screen = if screen { Some(screen_of(&started).await.ok_or("the computer shared no screen")?) } else { None };
        let devices = started.get("devices").and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
        if screen.is_none() && devices == 0 {
            return Err(REFUSED.into());
        }
        Ok(Self { connection, remote, session, screen, finger: Mutex::default(), over: tokio::sync::watch::Sender::new(None) })
    }

    async fn notify<B>(&self, method: &str, arguments: B) -> Result<(), String>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.remote.call_method(method, &arguments).await.map(|_| ()).map_err(text)
    }

    async fn button(&self, button: i32, pressed: bool) -> Result<(), String> {
        self.notify("NotifyPointerButton", (&self.session, Options::new(), button, u32::from(pressed))).await
    }

    async fn point(&self, x: f64, y: f64) -> Result<(), String> {
        let node = self.screen.map_or(0, |screen| screen.node);
        self.notify("NotifyPointerMotionAbsolute", (&self.session, Options::new(), node, x, y)).await
    }

    async fn scroll(&self, dx: f64, dy: f64, finish: bool) -> Result<(), String> {
        let options = Options::from([("finish", Value::from(finish))]);
        self.notify("NotifyPointerAxis", (&self.session, options, dx, dy)).await
    }

    /// Touch and pointer input on the shared screen, in its pixels.
    pub async fn display_input(&self, events: &[DisplayEvent], scale: f64) -> Result<(), String> {
        let screen = self.screen.ok_or("no screen is shared")?;
        let (right, bottom) = (f64::from(screen.width - 1), f64::from(screen.height - 1));
        let at = |x: f64, y: f64| ((x * scale).clamp(0.0, right), (y * scale).clamp(0.0, bottom));
        for event in events {
            match event {
                DisplayEvent::Pointer { x, y } => {
                    let (x, y) = at(*x, *y);
                    self.point(x, y).await?;
                }
                DisplayEvent::Down { slot: 0, x, y } => {
                    let at = at(*x, *y);
                    *self.finger.lock().await = Some(Finger { down: at, since: Instant::now(), dragging: false });
                    self.point(at.0, at.1).await?;
                }
                DisplayEvent::Move { slot: 0, x, y } => {
                    let at = at(*x, *y);
                    let mut finger = self.finger.lock().await;
                    match finger.as_mut() {
                        Some(finger) if finger.dragging => self.point(at.0, at.1).await?,
                        Some(finger) if finger.left(at) => {
                            finger.dragging = true;
                            self.button(BTN_LEFT, true).await?;
                            self.point(at.0, at.1).await?;
                        }
                        _ => {}
                    }
                }
                DisplayEvent::Up { slot: 0 } => {
                    if let Some(finger) = self.finger.lock().await.take() {
                        if finger.dragging {
                            self.button(BTN_LEFT, false).await?;
                        } else {
                            let button = if finger.since.elapsed() >= LONG_PRESS { BTN_RIGHT } else { BTN_LEFT };
                            self.button(button, true).await?;
                            self.button(button, false).await?;
                        }
                    }
                }
                DisplayEvent::Down { .. } | DisplayEvent::Move { .. } | DisplayEvent::Up { .. } => {}
                DisplayEvent::Button { button, pressed } => self.button(*button as i32, *pressed).await?,
                DisplayEvent::Scroll { dx, dy } => self.scroll(*dx, *dy, false).await?,
            }
        }
        Ok(())
    }

    pub async fn input(&self, events: &[InputEvent]) -> Result<(), String> {
        for event in events {
            match event {
                InputEvent::Move { dx, dy } => {
                    self.notify("NotifyPointerMotion", (&self.session, Options::new(), *dx, *dy)).await?;
                }
                InputEvent::Button { button, pressed } => self.button(button.code(), *pressed).await?,
                InputEvent::Click { button } => {
                    self.button(button.code(), true).await?;
                    self.button(button.code(), false).await?;
                }
                InputEvent::Scroll { dx, dy, stop } => self.scroll(*dx, *dy, *stop).await?,
                InputEvent::Key { code, pressed } => {
                    self.notify("NotifyKeyboardKeycode", (&self.session, Options::new(), *code as i32, u32::from(*pressed))).await?;
                }
                InputEvent::Text { text } => {
                    for character in text.chars() {
                        let keysym = crate::desktop_input::keysym(character) as i32;
                        for pressed in [1u32, 0] {
                            self.notify("NotifyKeyboardKeysym", (&self.session, Options::new(), keysym, pressed)).await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Wait until this session is over. Returns whether the computer ended it.
    pub async fn ended(&self) -> bool {
        let mut over = self.over.subscribe();
        let closed = async {
            let session = zbus::Proxy::new(&self.connection, PORTAL, &self.session, "org.freedesktop.portal.Session").await.ok()?;
            session.receive_signal("Closed").await.ok()?.next().await
        };
        tokio::select! {
            over = over.wait_for(Option::is_some) => over.is_ok_and(|by_computer| *by_computer == Some(true)),
            Some(_) = closed => true,
        }
    }

    /// The computer stopped taking input: tell everyone who waits in [`ended`](Self::ended).
    fn lost(&self) {
        self.over.send_if_modified(|over| over.is_none().then(|| *over = Some(true)).is_some());
    }

    pub async fn close(&self) {
        self.over.send_if_modified(|over| over.is_none().then(|| *over = Some(false)).is_some());
        if let Ok(session) = zbus::Proxy::new(&self.connection, PORTAL, &self.session, "org.freedesktop.portal.Session").await {
            let _ = session.call_method("Close", &()).await;
        }
    }
}

fn text(error: zbus::Error) -> String {
    error.to_string()
}

async fn screen_of(started: &Fields) -> Option<Screen> {
    let streams = Vec::<(u32, Fields)>::try_from(started.get("streams")?.clone()).ok()?;
    let (node, properties) = streams.into_iter().next()?;
    let (width, height) = properties.get("size").and_then(|v| <(i32, i32)>::try_from(v.clone()).ok())?;
    let serial = match properties.get("pipewire-serial").and_then(|v| u64::try_from(v).ok()) {
        Some(serial) => serial,
        None => crate::second_display::node_serial(node).await?,
    };
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    (width > 1 && height > 1).then_some(Screen { node, serial, width, height })
}

/// Call a portal method and wait for its request's answer.
async fn request<F, Fut>(connection: &zbus::Connection, timeout: Duration, call: F) -> Result<Fields, String>
where
    F: FnOnce(Options<'static>) -> Fut,
    Fut: Future<Output = zbus::Result<OwnedObjectPath>>,
{
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let token = format!("phone_link_{}", SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let sender = connection.unique_name().ok_or("no session bus name")?.trim_start_matches(':').replace('.', "_");
    let path = format!("{PATH}/request/{sender}/{token}");
    let pending = zbus::Proxy::new(connection, PORTAL, path, "org.freedesktop.portal.Request").await.map_err(text)?;
    let mut responses = pending.receive_signal("Response").await.map_err(text)?;
    call(Options::from([("handle_token", Value::from(token))])).await.map_err(text)?;
    let response = tokio::time::timeout(timeout, responses.next()).await;
    let Ok(response) = response else {
        let _ = pending.call_method("Close", &()).await;
        return Err("No one allowed this on the computer in time".into());
    };
    let (code, fields): (u32, Fields) =
        response.ok_or("the desktop portal stopped")?.body().deserialize().map_err(text)?;
    if code == 0 { Ok(fields) } else { Err(REFUSED.into()) }
}

enum Control {
    /// The question stays open when the phone gives up, so a retry uses it.
    Asking { wanted: bool },
    /// Refused or ended at the computer. Only [`Controls::start`] asks again.
    Stopped(String),
    Open { desktop: Arc<PortalDesktop>, used: Instant },
}

/// What each phone may control right now. An approval belongs to the phone
/// that asked for it.
#[derive(Default)]
pub struct Controls {
    phones: Mutex<HashMap<String, Control>>,
}

impl Controls {
    /// Errors are for the person holding the phone. `Err((true, _))` stays until
    /// [`start`](Self::start).
    pub async fn apply(self: &Arc<Self>, device_id: &str, events: &[InputEvent]) -> Result<(), (bool, String)> {
        let desktop = {
            let mut phones = self.phones.lock().await;
            match phones.get_mut(device_id) {
                Some(Control::Open { desktop, used }) => {
                    *used = Instant::now();
                    Arc::clone(desktop)
                }
                Some(Control::Stopped(reason)) => return Err((true, reason.clone())),
                Some(Control::Asking { wanted }) => {
                    *wanted = true;
                    return Err((false, WAITING.into()));
                }
                None => {
                    self.ask(&mut phones, device_id);
                    return Err((false, WAITING.into()));
                }
            }
        };
        if desktop.input(events).await.is_err() {
            desktop.lost();
            self.ended(device_id, &desktop).await;
            return Err((true, ENDED.into()));
        }
        Ok(())
    }

    /// The person holding the phone wants control after it was refused or ended.
    pub async fn start(self: &Arc<Self>, device_id: &str) {
        let mut phones = self.phones.lock().await;
        if matches!(phones.get(device_id), None | Some(Control::Stopped(_))) {
            self.ask(&mut phones, device_id);
        }
    }

    fn ask(self: &Arc<Self>, phones: &mut HashMap<String, Control>, device_id: &str) {
        phones.insert(device_id.into(), Control::Asking { wanted: true });
        let (controls, phone) = (Arc::clone(self), device_id.to_owned());
        tokio::spawn(async move {
            let question = question().await;
            let wanted = matches!(controls.phones.lock().await.get(&phone), Some(Control::Asking { wanted: true }));
            let answer = if wanted { PortalDesktop::open(false).await } else { Err(REFUSED.into()) };
            drop(question);
            controls.answered(&phone, answer).await;
        });
    }

    async fn answered(self: &Arc<Self>, device_id: &str, answer: Result<PortalDesktop, String>) {
        let mut phones = self.phones.lock().await;
        let wanted = matches!(phones.get(device_id), Some(Control::Asking { wanted: true }));
        if !wanted {
            if matches!(phones.get(device_id), Some(Control::Asking { .. })) {
                phones.remove(device_id);
            }
            drop(phones);
            if let Ok(desktop) = answer {
                desktop.close().await;
            }
            return;
        }
        match answer {
            Ok(desktop) => {
                let desktop = Arc::new(desktop);
                phones.insert(device_id.into(), Control::Open { desktop: Arc::clone(&desktop), used: Instant::now() });
                crate::views::changed();
                let controls = Arc::downgrade(self);
                let phone = device_id.to_owned();
                tokio::spawn(async move {
                    let ended = desktop.ended();
                    tokio::pin!(ended);
                    loop {
                        tokio::select! {
                            by_computer = &mut ended => {
                                if by_computer && let Some(controls) = controls.upgrade() {
                                    controls.ended(&phone, &desktop).await;
                                }
                                return;
                            }
                            () = tokio::time::sleep(Duration::from_secs(30)) => {}
                        }
                        let Some(controls) = controls.upgrade() else { return };
                        let idle = match controls.phones.lock().await.get(&phone) {
                            Some(Control::Open { desktop: open, used }) if Arc::ptr_eq(open, &desktop) => used.elapsed() > IDLE_CLOSE,
                            _ => return,
                        };
                        if idle {
                            controls.forget(&phone, &desktop).await;
                            return;
                        }
                    }
                });
            }
            Err(reason) => {
                eprintln!("remote input: {reason}");
                phones.insert(device_id.into(), Control::Stopped(reason));
            }
        }
    }

    /// Phones that may use the keyboard and pointer now.
    pub async fn open_phones(&self) -> Vec<String> {
        let phones = self.phones.lock().await;
        phones.iter().filter(|(_, control)| matches!(control, Control::Open { .. })).map(|(id, _)| id.clone()).collect()
    }

    /// End a phone's control from the computer, until its person asks again.
    pub async fn stop(&self, device_id: &str) -> bool {
        let open = match self.phones.lock().await.get(device_id) {
            Some(Control::Open { desktop, .. }) => Arc::clone(desktop),
            _ => return false,
        };
        self.ended(device_id, &open).await;
        true
    }

    /// Use an approved screen's keyboard and pointer for the phone's other input too.
    pub async fn adopt(&self, device_id: &str, desktop: Arc<PortalDesktop>) {
        let previous = self.phones.lock().await.insert(device_id.into(), Control::Open { desktop, used: Instant::now() });
        crate::views::changed();
        end(previous).await;
    }

    /// Close this approval.
    pub async fn forget(&self, device_id: &str, desktop: &Arc<PortalDesktop>) {
        self.replace(device_id, desktop, None).await;
    }

    /// The computer ended this approval.
    pub async fn ended(&self, device_id: &str, desktop: &Arc<PortalDesktop>) {
        self.replace(device_id, desktop, Some(Control::Stopped(ENDED.into()))).await;
    }

    async fn replace(&self, device_id: &str, desktop: &Arc<PortalDesktop>, next: Option<Control>) {
        let mut phones = self.phones.lock().await;
        if matches!(phones.get(device_id), Some(Control::Open { desktop: open, .. }) if Arc::ptr_eq(open, desktop)) {
            let previous = match next {
                Some(next) => phones.insert(device_id.into(), next),
                None => phones.remove(device_id),
            };
            drop(phones);
            end(previous).await;
        }
    }

    /// Withdraw the phone's control.
    pub async fn close(&self, device_id: &str) {
        let mut phones = self.phones.lock().await;
        if let Some(Control::Asking { wanted }) = phones.get_mut(device_id) {
            *wanted = false;
            return;
        }
        let previous = phones.remove(device_id);
        drop(phones);
        end(previous).await;
    }
}

async fn end(control: Option<Control>) {
    if let Some(Control::Open { desktop, .. }) = control {
        crate::views::changed();
        desktop.close().await;
    }
}
