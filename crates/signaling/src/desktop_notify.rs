//! Phone Link's own desktop notifications, sent by this process so that the
//! desktop shows them under its name.

use std::collections::HashMap;

use futures_util::StreamExt;
use zbus::zvariant::Value;

const DEST: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

#[derive(Default)]
pub struct Notice<'a> {
    pub icon: &'a str,
    pub title: &'a str,
    /// The desktop may read this as markup.
    pub body: &'a str,
    pub urgent: bool,
    /// How long it stays, or the desktop's own choice.
    pub stay: Option<std::time::Duration>,
    /// Action name and label. The name `default` is a click on the notice.
    pub actions: &'a [(&'a str, &'a str)],
}

pub struct Shown {
    proxy: zbus::Proxy<'static>,
    signals: zbus::proxy::SignalStream<'static>,
    id: u32,
}

pub async fn show(notice: Notice<'_>) -> zbus::Result<Shown> {
    static BUS: tokio::sync::OnceCell<zbus::Connection> = tokio::sync::OnceCell::const_new();
    let connection = BUS.get_or_try_init(zbus::Connection::session).await?;
    let proxy = zbus::Proxy::new(connection, DEST, PATH, DEST).await?;
    // Listen first: an answer can follow the call at once.
    let signals = proxy.receive_all_signals().await?;
    let actions: Vec<&str> = notice.actions.iter().flat_map(|(name, label)| [*name, *label]).collect();
    let mut hints = HashMap::from([("desktop-entry", Value::from("dev.enzim.PhoneLink"))]);
    if notice.urgent {
        hints.insert("urgency", Value::from(2u8));
    }
    let stay = notice.stay.map_or(-1, |stay| i32::try_from(stay.as_millis()).unwrap_or(i32::MAX));
    let id = proxy
        .call("Notify", &("Phone Link", 0u32, notice.icon, notice.title, notice.body, actions, hints, stay))
        .await?;
    Ok(Shown { proxy, signals, id })
}

impl Shown {
    /// The chosen action, or nothing when the notice is closed.
    pub async fn answer(&mut self) -> Option<String> {
        while let Some(signal) = self.signals.next().await {
            let header = signal.header();
            match header.member().map(|member| member.as_str()) {
                Some("ActionInvoked") => match signal.body().deserialize::<(u32, String)>() {
                    Ok((id, action)) if id == self.id => return Some(action),
                    _ => {}
                },
                Some("NotificationClosed") => match signal.body().deserialize::<(u32, u32)>() {
                    Ok((id, _)) if id == self.id => return None,
                    _ => {}
                },
                _ => {}
            }
        }
        None
    }

    pub async fn close(self) {
        let _: zbus::Result<()> = self.proxy.call("CloseNotification", &(self.id,)).await;
    }
}
