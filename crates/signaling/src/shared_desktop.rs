use phone_link_webrtc_ipc::compositor::{Compositor, Error as CompositorError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const MAX_REPLY: usize = 262_144;
const RPC_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone)]
pub struct DesktopTarget {
    pub runroot: PathBuf,
    pub buildroot: PathBuf,
    pub instance: String,
    pub display: String,
    pub pid: u32,
    pub start_ticks: u64,
    runtime: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DesktopOutput {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    #[serde(rename = "refreshRate")]
    pub refresh: f64,
    #[serde(default)]
    pub focused: bool,
    pub transform: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DesktopWindow {
    pub window_id: String,
    /// Empty for roots and older endpoints that do not report ancestry.
    #[serde(default)]
    pub parent_window_id: String,
    pub pid: u32,
    pub title: String,
    pub class: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub floating: bool,
    #[serde(default)]
    pub xwayland: bool,
}

pub(crate) fn placeholder_helper() -> PathBuf {
    std::env::var_os("ENZREMOTE_PLACEHOLDER_HELPER")
        .map_or_else(|| PathBuf::from("/usr/lib/enzimos-desktop/bin/enzui-remote-placeholder"), PathBuf::from)
}

pub fn lending_supported() -> bool {
    let Some(root) = std::env::var_os("ENZREMOTE_DESKTOP_RUNROOT") else { return false };
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") else { return false };
    let Ok(instance) = std::fs::read_to_string(Path::new(&root).join("instance")) else { return false };
    let instance = instance.trim();
    endpoint_name(instance) && placeholder_helper().is_file()
        && Path::new(&runtime).join("hypr").join(instance).join(".enzremote.sock").exists()
}

// Installed desktops keep their existing monitor picker and portal approval.
pub fn mirror_supported() -> bool {
    !crate::portal_desktop::supported() && lending_supported()
}

fn app_window_root(windows: &[DesktopWindow], selected: &DesktopWindow) -> Result<String, String> {
    let mut current = selected;
    for _ in 0..32 {
        if current.parent_window_id.is_empty() {
            return Ok(current.window_id.clone());
        }
        let parent = windows
            .iter()
            .find(|window| window.window_id == current.parent_window_id)
            .ok_or("Desktop app window parent is unavailable")?;
        if parent.pid != selected.pid {
            return Ok(current.window_id.clone());
        }
        current = parent;
    }
    Err("Desktop app window ancestry is cyclic or too deep".into())
}

impl DesktopTarget {
    pub(crate) async fn output(&self, name: Option<&str>) -> Result<DesktopOutput, String> {
        self.check_process().await?;
        let response = match self
            .ask_compositor(|compositor| compositor.query_json("monitors", RPC_TIMEOUT))
            .await
        {
            Ok(response) if response.len() <= 131_072 => response,
            Err(CompositorError::TimedOut) => return Err("Desktop output query timed out".into()),
            Err(CompositorError::Unavailable(_)) => {
                return Err("Desktop output query failed".into());
            }
            Ok(_) | Err(_) => return Err("Invalid desktop output response".into()),
        };
        let outputs: Vec<DesktopOutput> =
            serde_json::from_str(&response).map_err(|_| "Invalid desktop output metadata")?;
        let output = select_desktop_output(outputs, name)?;
        self.check_process().await?;
        Ok(output)
    }

    /// Whether a window of this app is open on the desktop.
    pub(crate) async fn shows(&self, app_id: &str) -> Result<bool, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Client {
            class: String,
            initial_class: String,
        }
        self.check_process().await?;
        let response = self
            .ask_compositor(|compositor| compositor.query_json("clients", RPC_TIMEOUT))
            .await
            .map_err(|error| error.to_string())?;
        let clients: Vec<Client> = serde_json::from_str(&response).map_err(|error| error.to_string())?;
        Ok(clients.iter().any(|client| client.class == app_id || client.initial_class == app_id))
    }

    async fn ask_compositor<F>(&self, request: F) -> Result<String, CompositorError>
    where
        F: FnOnce(&Compositor) -> Result<String, CompositorError> + Send + 'static,
    {
        let compositor = Compositor::in_runtime(&self.runtime, &self.instance)?;
        tokio::task::spawn_blocking(move || request(&compositor))
            .await
            .unwrap_or_else(|error| Err(CompositorError::Unavailable(error.to_string())))
    }

    pub(crate) fn control_socket(&self) -> PathBuf {
        self.runtime
            .join("hypr")
            .join(&self.instance)
            .join(".enzremote.sock")
    }

    pub(crate) async fn open_window(
        plan: &crate::launcher::LaunchPlan,
    ) -> Result<Option<(Self, String)>, String> {
        let Some(target) = Self::from_environment().await? else { return Ok(None) };
        let windows = target.connect().await?.windows().await?;
        let mut fallback = None;
        let mut ambiguous = false;
        let mut exact_x11 = false;
        for window in windows.iter().rev() {
            let exact = plan.window_classes.iter().any(|id| id.eq_ignore_ascii_case(&window.class));
            if exact {
                if !window.xwayland {
                    return Ok(Some((target, app_window_root(&windows, window)?)));
                }
                exact_x11 = true;
                continue;
            }
            if plan.iced {
                let Ok(exe) = tokio::fs::read_link(format!("/proc/{}/exe", window.pid)).await else { continue };
                if exe.file_name().and_then(|name| name.to_str()) != plan.window_classes.first().map(String::as_str) {
                    continue;
                }
            } else if !plan.startup_class.as_ref().is_some_and(|class| class.eq_ignore_ascii_case(&window.class)) {
                continue;
            }
            let root = app_window_root(&windows, window)?;
            ambiguous |= plan.shared_class || fallback.as_ref().is_some_and(|(id, _)| *id != root);
            fallback = Some((root, window.xwayland));
        }
        if exact_x11 || matches!(fallback, Some((_, true))) && !ambiguous {
            return Err("This app uses X11. Open it in Wayland mode to use it on your phone.".into());
        }
        if ambiguous {
            return Err("Choose a window on your computer and share its screen instead.".into());
        }
        if let Some((id, _)) = fallback {
            return Ok(Some((target, id)));
        }
        Ok(None)
    }

    pub(crate) fn installation(&self) -> Result<PathBuf, String> {
        let root = std::env::var_os("ENZREMOTE_DESKTOP_ROOT")
            .map(PathBuf::from)
            .or_else(|| Path::new("/usr/share/enzimos-desktop/enzui-hypr").is_file().then(|| PathBuf::from("/usr/share/enzimos-desktop")))
            .or_else(|| self.buildroot.parent()?.parent().map(Path::to_path_buf))
            .ok_or("Desktop installation root is unavailable")?;
        if !root.is_absolute() || !root.join("enzui-hypr").is_file() {
            return Err("Invalid desktop installation root".into());
        }
        Ok(root)
    }

    /// The desktop, when it can lend its windows to a phone.
    pub async fn from_environment() -> Result<Option<Self>, String> {
        if std::env::var_os("ENZREMOTE_DESKTOP_RUNROOT").is_none() {
            return Ok(None);
        }
        if !lending_supported() {
            return Err("Sign out and back in on your computer to use apps on your phone.".into());
        }
        Self::current().await
    }

    /// Reads one explicitly selected desktop; missing configuration never selects the host implicitly.
    pub async fn current() -> Result<Option<Self>, String> {
        let Some(runroot) = std::env::var_os("ENZREMOTE_DESKTOP_RUNROOT") else {
            return Ok(None);
        };
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or("XDG_RUNTIME_DIR is required for desktop control")?;
        let buildroot = std::env::var_os("ENZREMOTE_DESKTOP_BUILDROOT")
            .map(PathBuf::from)
            .unwrap_or_else(phone_link_session::compositor_buildroot);
        Self::read(Path::new(&runroot), &runtime, buildroot)
            .await
            .map(Some)
    }

    pub async fn read(runroot: &Path, runtime: &Path, buildroot: PathBuf) -> Result<Self, String> {
        if !runroot.is_absolute() || !runtime.is_absolute() || !buildroot.is_absolute() {
            return Err("Desktop paths must be absolute".into());
        }
        let instance = small_file(&runroot.join("instance")).await?;
        let display = small_file(&runroot.join("wayland-display")).await?;
        if !endpoint_name(&instance) || !endpoint_name(&display) {
            return Err("Invalid desktop endpoint metadata".into());
        }
        let pid = small_file(&runroot.join("hyprland.pid"))
            .await?
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid > 1)
            .ok_or("Invalid desktop process identity")?;
        let start_ticks = small_file(&runroot.join("hyprland.pid.start"))
            .await?
            .parse::<u64>()
            .map_err(|_| "Invalid desktop start identity")?;
        Ok(Self {
            runroot: runroot.into(),
            buildroot,
            instance,
            display,
            pid,
            start_ticks,
            runtime: runtime.into(),
        })
    }

    /// Holds a private, peer-PID-checked control connection; dropping it revokes its compositor ownership.
    pub async fn connect(&self) -> Result<DesktopConnection, String> {
        tokio::time::timeout(RPC_TIMEOUT, async {
            self.check_process().await?;
            let stream = UnixStream::connect(self.control_socket())
                .await
                .map_err(|error| format!("Shared desktop is unavailable: {error}"))?;
            let peer = stream.peer_cred().map_err(|error| error.to_string())?;
            let uid = tokio::fs::metadata("/proc/self")
                .await
                .map_err(|error| error.to_string())?
                .uid();
            if peer.uid() != uid
                || peer.pid().and_then(|pid| u32::try_from(pid).ok()) != Some(self.pid)
            {
                return Err("Desktop control peer does not match its process identity".into());
            }
            self.check_process().await?;
            Ok(DesktopConnection {
                stream: Some(BufReader::new(stream)),
            })
        })
        .await
        .map_err(|_| "Desktop connection timed out".to_owned())?
    }

    async fn check_process(&self) -> Result<(), String> {
        let stat = tokio::fs::read_to_string(format!("/proc/{}/stat", self.pid))
            .await
            .map_err(|_| "Desktop process is no longer running")?;
        if process_start(&stat) != Some(self.start_ticks) {
            return Err("Desktop process identity changed".into());
        }
        Ok(())
    }
}

pub struct DesktopConnection {
    stream: Option<BufReader<UnixStream>>,
}

impl DesktopConnection {
    pub async fn windows(&mut self) -> Result<Vec<DesktopWindow>, String> {
        let response = self.request(json!({"op":"list"})).await?;
        serde_json::from_value(
            response
                .get("windows")
                .cloned()
                .ok_or("Missing desktop window list")?,
        )
        .map_err(|error| format!("Invalid desktop window list: {error}"))
    }

    pub async fn status(&mut self) -> Result<Value, String> {
        self.request(json!({"op":"status"})).await
    }

    pub async fn capabilities(&mut self) -> Result<Value, String> {
        self.request(json!({"op":"ping"})).await
    }

    pub(crate) async fn request(&mut self, mut request: Value) -> Result<Value, String> {
        let object = request
            .as_object_mut()
            .ok_or("Control request must be an object")?;
        object.insert("v".into(), json!(1));
        let mut encoded = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        if encoded.len() > 65_535 {
            return Err("Desktop control request exceeds its bound".into());
        }
        encoded.push(b'\n');
        let mut stream = self
            .stream
            .take()
            .ok_or("Desktop control connection is closed")?;
        let result = tokio::time::timeout(RPC_TIMEOUT, async {
            stream
                .get_mut()
                .write_all(&encoded)
                .await
                .map_err(|error| error.to_string())?;
            let line = bounded_line(&mut stream).await?;
            let response: Value = serde_json::from_slice(&line)
                .map_err(|error| format!("Invalid desktop reply: {error}"))?;
            if response.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Desktop request was rejected")
                    .chars()
                    .take(240)
                    .collect());
            }
            Ok(response)
        })
        .await
        .unwrap_or_else(|_| Err("Desktop control request timed out".to_owned()));
        if result.is_ok() {
            self.stream = Some(stream);
        }
        result
    }
}

async fn bounded_line(stream: &mut BufReader<UnixStream>) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    loop {
        let available = stream.fill_buf().await.map_err(|error| error.to_string())?;
        if available.is_empty() {
            return Err("Desktop closed its control connection".into());
        }
        let end = available.iter().position(|byte| *byte == b'\n');
        let count = end.map_or(available.len(), |offset| offset + 1);
        if line.len() + count > MAX_REPLY {
            return Err("Desktop control reply exceeds its bound".into());
        }
        line.extend_from_slice(&available[..count]);
        stream.consume(count);
        if end.is_some() {
            return Ok(line);
        }
    }
}

async fn small_file(path: &Path) -> Result<String, String> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|error| format!("Desktop metadata unavailable: {error}"))?;
    if !metadata.is_file() || metadata.len() > 4096 {
        return Err("Invalid desktop metadata file".into());
    }
    let text = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| error.to_string())?;
    if text.len() > 4096 {
        return Err("Desktop metadata exceeds its bound".into());
    }
    Ok(text.trim().into())
}

fn select_desktop_output(
    outputs: Vec<DesktopOutput>,
    name: Option<&str>,
) -> Result<DesktopOutput, String> {
    let mut outputs: Vec<_> = outputs
        .into_iter()
        .filter(|output| {
            !output.name.starts_with("ENZREMOTE-") && output.width >= 240 && output.height >= 240
        })
        .collect();
    outputs.sort_by_key(|output| !output.focused);
    let output = outputs
        .into_iter()
        .find(|output| name.is_none_or(|name| name == output.name))
        .ok_or("Desktop output is unavailable")?;
    if !endpoint_name(&output.name)
        || output.width > 8192
        || output.height > 8192
        || output.transform != 0
        || !output.scale.is_finite()
        || !(0.5..=4.).contains(&output.scale)
        || !output.refresh.is_finite()
    {
        return Err("Desktop output geometry is unsupported".into());
    }
    Ok(output)
}

fn endpoint_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 180
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        && value != "."
        && value != ".."
}

fn process_start(stat: &str) -> Option<u64> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: &str, pid: u32, parent: Option<&str>) -> DesktopWindow {
        let mut value = serde_json::json!({"window_id":id,"pid":pid,"title":"fixture","class":"fixture",
            "x":0,"y":0,"width":400,"height":300,"floating":true});
        if let Some(parent) = parent {
            value["parent_window_id"] = parent.into();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn app_selection_does_not_cross_processes_or_follow_invalid_ancestry() {
        let windows = vec![
            window("1", 10, None),
            window("2", 20, Some("1")),
            window("3", 10, Some("missing")),
            window("4", 10, Some("5")),
            window("5", 10, Some("4")),
        ];
        assert_eq!(app_window_root(&windows, &windows[1]).unwrap(), "2");
        assert!(app_window_root(&windows, &windows[2]).is_err());
        assert!(app_window_root(&windows, &windows[3]).is_err());
    }

    fn output(name: &str, focused: bool) -> DesktopOutput {
        DesktopOutput {
            name: name.into(),
            width: 1440,
            height: 900,
            scale: 1.,
            refresh: 60.,
            focused,
            transform: 0,
        }
    }

    #[test]
    fn output_selection_excludes_loan_canvases_and_honors_explicit_selection() {
        let outputs = vec![
            output("ENZREMOTE-APP", true),
            output("DP-1", false),
            output("HDMI-A-1", true),
        ];
        assert_eq!(
            select_desktop_output(outputs.clone(), None).unwrap().name,
            "HDMI-A-1"
        );
        assert_eq!(
            select_desktop_output(outputs.clone(), Some("DP-1"))
                .unwrap()
                .name,
            "DP-1"
        );
        assert!(select_desktop_output(outputs.clone(), Some("ENZREMOTE-APP")).is_err());
        assert!(select_desktop_output(outputs, Some("missing")).is_err());
    }

    #[test]
    fn endpoint_and_process_identity_are_not_path_or_pid_only_checks() {
        assert!(endpoint_name("hash_1234_5678"));
        for invalid in ["", "..", "../another", "/absolute", "one two"] {
            assert!(!endpoint_name(invalid));
        }
        let suffix = (0..20).map(|n| n.to_string()).collect::<Vec<_>>().join(" ");
        assert_eq!(
            process_start(&format!("123 (name with ) spaces) {suffix}")),
            Some(19)
        );
        assert_eq!(process_start("bad stat"), None);
    }

    #[tokio::test]
    async fn oversized_or_unterminated_replies_fail_closed() {
        let (local, mut remote) = UnixStream::pair().unwrap();
        let sender = tokio::spawn(async move {
            let _ = remote.write_all(&vec![b'x'; MAX_REPLY + 1]).await;
        });
        let mut reader = BufReader::new(local);
        assert!(
            bounded_line(&mut reader)
                .await
                .unwrap_err()
                .contains("bound")
        );
        drop(reader);
        sender.await.unwrap();
        let (local, remote) = UnixStream::pair().unwrap();
        drop(remote);
        assert!(
            bounded_line(&mut BufReader::new(local))
                .await
                .unwrap_err()
                .contains("closed")
        );
    }
}
