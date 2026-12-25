//! What phones see or control on this computer right now, for the person at it.

use serde::Serialize;
use tokio::sync::Notify;

static CHANGED: Notify = Notify::const_new();

/// Call after a stream or an approval starts or ends.
pub fn changed() {
    CHANGED.notify_one();
}

pub(crate) async fn next_change() {
    CHANGED.notified().await;
    // A view starts and ends in several steps.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A whole screen, with keyboard and pointer.
    Desktop,
    /// Keyboard and pointer without a picture.
    Control,
    /// One app on its own screen.
    App,
}

/// `session_stop` takes this ID for a [`Kind::Control`].
pub(crate) fn control_id(device_id: &str) -> String {
    format!("{CONTROL}{device_id}")
}

pub(crate) fn controlled_by(id: &str) -> Option<&str> {
    id.strip_prefix(CONTROL)
}

// Session IDs have no colon.
const CONTROL: &str = "control:";
