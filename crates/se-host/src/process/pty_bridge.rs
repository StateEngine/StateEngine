//! Contained Unix PTY bridge for modern desktop terminals (Linux Wayland/X11 & macOS).
//!
//! 100% safe Rust — all low-level PTY, `poll`, `SO_PEERCRED`/`getpeereid`,
//! `TIOCSWINSZ`, and framed codec primitives live in `se_proc::pty_bridge`.
#![cfg(unix)]

use super::window::TerminalViewer;
pub use se_proc::pty_bridge::{
    PTY_BRIDGE_HANDSHAKE_LEN, PTY_BRIDGE_MAX_CHUNK, PTY_BRIDGE_TAG_DATA, PTY_BRIDGE_TAG_EOF,
    PTY_BRIDGE_TAG_RESIZE, PtyPair,
};
use se_types::{Result, SeError};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub const PTY_BRIDGE_TOKEN_FILE: &str = "t";
pub const PTY_BRIDGE_SOCK_FILE: &str = "s";

pub(crate) struct PtyBridgeHandle {
    cancel: Arc<AtomicBool>,
    viewer_disconnected: Arc<AtomicBool>,
    task: Option<std::thread::JoinHandle<()>>,
}

impl PtyBridgeHandle {
    pub(crate) fn viewer_disconnected(&self) -> bool {
        self.viewer_disconnected.load(Ordering::Acquire)
    }
}

impl Drop for PtyBridgeHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(handle) = self.task.take() {
            let _ = handle.join();
        }
    }
}

/// RAII owner for the viewer launcher child process; guarantees reaping or
/// detached reaping across every early return or error path.
struct LauncherGuard(Option<Child>);

impl LauncherGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn poll_reap(&mut self) {
        poll_reap_launcher(&mut self.0);
    }

    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for LauncherGuard {
    fn drop(&mut self) {
        reap_or_detach_launcher(self.0.take());
    }
}

struct PtyBridgeDir {
    path: PathBuf,
}

impl PtyBridgeDir {
    fn create() -> Result<Self> {
        let mut nonce = [0u8; 8];
        se_proc::fill_entropy(&mut nonce)
            .map_err(|e| se_core::scope::unreadable("PTY bridge entropy", &e.to_string()))?;
        let name = format!("se-pty-{}", se_types::hex_lower(&nonce));
        let path = short_socket_base().join(name);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| se_core::scope::unreadable("PTY bridge directory", &e.to_string()))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(&self) {
        let _ = fs::remove_file(self.path.join(PTY_BRIDGE_TOKEN_FILE));
        let _ = fs::remove_file(self.path.join(PTY_BRIDGE_SOCK_FILE));
        let _ = fs::remove_file(self.path.join("run.command"));
        let _ = fs::remove_dir(&self.path);
    }
}

impl Drop for PtyBridgeDir {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn short_socket_base() -> PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let candidate = PathBuf::from(dir);
        if candidate.is_dir() && candidate.as_os_str().len() <= 64 {
            return candidate;
        }
    }
    let tmp = std::env::temp_dir();
    if tmp.as_os_str().len() <= 64 {
        return tmp;
    }
    PathBuf::from("/tmp")
}

pub(crate) fn open_pty_pair() -> Result<PtyPair> {
    se_proc::pty_bridge::open_pty_pair()
        .map_err(|e| se_core::scope::unreadable("private PTY", &e.to_string()))
}

struct PreparedBridge {
    dir: PtyBridgeDir,
    listener: UnixListener,
    token: [u8; 32],
}

fn prepare_bridge_listener() -> Result<PreparedBridge> {
    let dir = PtyBridgeDir::create()?;
    let mut token = [0u8; 32];
    se_proc::fill_entropy(&mut token)
        .map_err(|e| se_core::scope::unreadable("PTY bridge token", &e.to_string()))?;
    let token_path = dir.path().join(PTY_BRIDGE_TOKEN_FILE);
    let mut token_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&token_path)
        .map_err(|e| se_core::scope::unreadable("PTY bridge token file", &e.to_string()))?;
    token_file
        .write_all(se_types::hex_lower(&token).as_bytes())
        .map_err(|e| se_core::scope::unreadable("PTY bridge token write", &e.to_string()))?;
    drop(token_file);

    let sock_path = dir.path().join(PTY_BRIDGE_SOCK_FILE);
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| se_core::scope::unreadable("PTY bridge socket", &e.to_string()))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
        .map_err(|e| se_core::scope::unreadable("PTY bridge socket mode", &e.to_string()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| se_core::scope::unreadable("PTY bridge socket flags", &e.to_string()))?;
    Ok(PreparedBridge {
        dir,
        listener,
        token,
    })
}

pub(crate) fn start_bridge(
    master: File,
    viewers: &[TerminalViewer],
    title: &str,
    se_exe: &Path,
    wake: Arc<super::events::Wake>,
    deadline: Instant,
) -> Result<PtyBridgeHandle> {
    const FALLBACK_SLICE: std::time::Duration = std::time::Duration::from_secs(3);
    let mut tried = Vec::new();
    let mut accepted = None;
    for (idx, viewer) in viewers.iter().enumerate() {
        let is_last = idx + 1 == viewers.len();
        let attempt_deadline = if is_last {
            deadline
        } else {
            deadline.min(Instant::now() + FALLBACK_SLICE)
        };
        let prepared = prepare_bridge_listener()?;
        let mut launcher = match spawn_viewer(viewer, se_exe, prepared.dir.path(), title) {
            Ok(child) => LauncherGuard::new(child),
            Err(err) => {
                tried.push(err.to_string());
                continue;
            }
        };
        match accept_verified(
            &prepared,
            &mut launcher,
            attempt_deadline,
            viewer.display_name(),
        ) {
            Ok((stream, cols, rows)) => {
                accepted = Some((prepared, launcher, stream, cols, rows));
                break;
            }
            Err(err) => {
                tried.push(err.to_string());
                drop(launcher);
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
    }
    let Some((prepared, mut launcher, stream, cols, rows)) = accepted else {
        return Err(SeError::new(se_types::Detail::WindowUnavailable(
            se_types::details::WindowUnavailable { tried },
        )));
    };
    let _ = fs::remove_file(prepared.dir.path().join(PTY_BRIDGE_TOKEN_FILE));
    let _ = fs::remove_file(prepared.dir.path().join(PTY_BRIDGE_SOCK_FILE));
    se_proc::pty_bridge::set_winsize(master.as_raw_fd(), cols, rows)
        .map_err(|e| se_core::scope::unreadable("PTY initial winsize", &e.to_string()))?;
    se_proc::pty_bridge::set_nonblocking(master.as_raw_fd())
        .map_err(|e| se_core::scope::unreadable("PTY master flags", &e.to_string()))?;
    stream
        .set_nonblocking(true)
        .map_err(|e| se_core::scope::unreadable("PTY bridge stream flags", &e.to_string()))?;

    let cancel = Arc::new(AtomicBool::new(false));
    let viewer_disconnected = Arc::new(AtomicBool::new(false));
    let pump_cancel = Arc::clone(&cancel);
    let pump_disconnected = Arc::clone(&viewer_disconnected);
    let dir = prepared.dir;
    let moved_launcher = LauncherGuard(launcher.take());
    let task = std::thread::Builder::new()
        .name("se-pty-bridge".into())
        .spawn(move || {
            pump_loop(
                master,
                stream,
                moved_launcher,
                &pump_cancel,
                &pump_disconnected,
                Some(&wake),
            );
            drop(dir);
        })
        .map_err(|e| se_core::scope::unreadable("PTY bridge pump thread", &e.to_string()))?;
    Ok(PtyBridgeHandle {
        cancel,
        viewer_disconnected,
        task: Some(task),
    })
}

/// Filter host environment to an explicit desktop allowlist so host/provider
/// credentials never leak into spawned user terminal windows.
fn desktop_env_allowlist(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    const EXACT: &[&str] = &[
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_DATA_DIRS",
        "XAUTHORITY",
        "HOME",
        "USER",
        "PATH",
        "LANG",
        "TERM",
    ];
    vars.into_iter()
        .filter(|(key, _)| {
            key.to_str()
                .is_some_and(|k| EXACT.contains(&k) || k.starts_with("LC_"))
        })
        .collect()
}

fn spawn_viewer(
    viewer: &TerminalViewer,
    se_exe: &Path,
    bridge_dir: &Path,
    title: &str,
) -> Result<Child> {
    let (program, args) = viewer.build_command(se_exe, bridge_dir, title)?;
    let mut cmd = Command::new(&program);
    cmd.env_clear()
        .envs(desktop_env_allowlist(std::env::vars_os()))
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().map_err(|e| {
        SeError::new(se_types::Detail::WindowUnavailable(
            se_types::details::WindowUnavailable {
                tried: vec![format!("{} failed to spawn: {e}", program.display())],
            },
        ))
    })
}

fn poll_reap_launcher(launcher: &mut Option<Child>) {
    if let Some(child) = launcher.as_mut()
        && matches!(child.try_wait(), Ok(Some(_)) | Err(_))
    {
        *launcher = None;
    }
}

fn reap_or_detach_launcher(mut launcher: Option<Child>) {
    poll_reap_launcher(&mut launcher);
    if let Some(mut child) = launcher {
        let _ = std::thread::Builder::new()
            .name("se-pty-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

fn accept_verified(
    prepared: &PreparedBridge,
    launcher: &mut LauncherGuard,
    deadline: Instant,
    viewer_name: &str,
) -> Result<(UnixStream, u16, u16)> {
    let listen_fd = prepared.listener.as_raw_fd();
    loop {
        launcher.poll_reap();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(SeError::new(se_types::Detail::WindowUnavailable(
                se_types::details::WindowUnavailable {
                    tried: vec![format!(
                        "{viewer_name} did not connect to the PTY bridge before the launch deadline"
                    )],
                },
            )));
        }
        let timeout_ms = remaining.as_millis().clamp(1, 50) as i32;
        let ready = se_proc::pty_bridge::poll_readable(listen_fd, timeout_ms)
            .map_err(|e| se_core::scope::unreadable("PTY bridge poll", &e.to_string()))?;
        if !ready {
            continue;
        }
        let Ok((mut stream, _)) = prepared.listener.accept() else {
            continue;
        };
        if !se_proc::pty_bridge::peer_uid_matches(&stream) {
            continue;
        }
        if stream.set_nonblocking(true).is_err() {
            continue;
        }
        let mut hs = [0u8; PTY_BRIDGE_HANDSHAKE_LEN];
        if se_proc::pty_bridge::read_exact_until(&mut stream, &mut hs, deadline).is_err() {
            continue;
        }
        if !constant_time_eq(&hs[..32], &prepared.token) {
            continue;
        }
        let cols = u16::from_be_bytes([hs[32], hs[33]]);
        let rows = u16::from_be_bytes([hs[34], hs[35]]);
        if cols == 0 || rows == 0 {
            continue;
        }
        if Instant::now() >= deadline {
            return Err(SeError::new(se_types::Detail::WindowUnavailable(
                se_types::details::WindowUnavailable {
                    tried: vec![format!(
                        "{viewer_name} completed handshake after the launch deadline"
                    )],
                },
            )));
        }
        return Ok((stream, cols, rows));
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn pump_loop(
    mut master: File,
    mut stream: UnixStream,
    mut launcher: LauncherGuard,
    cancel: &AtomicBool,
    viewer_disconnected: &AtomicBool,
    wake: Option<&Arc<super::events::Wake>>,
) {
    let master_fd = master.as_raw_fd();
    let stream_fd = stream.as_raw_fd();
    let mut pty_buf = vec![0u8; PTY_BRIDGE_MAX_CHUNK];
    let mut frame_buf = Vec::with_capacity(4096);
    let mut disconnected = false;

    while !cancel.load(Ordering::Acquire) {
        launcher.poll_reap();
        let Ok((pty_ready, sock_ready)) = se_proc::pty_bridge::poll_two(master_fd, stream_fd, 50)
        else {
            break;
        };
        if pty_ready {
            match master.read(&mut pty_buf) {
                Ok(0) => {
                    let _ = se_proc::pty_bridge::write_frame_cancellable(
                        &mut stream,
                        PTY_BRIDGE_TAG_EOF,
                        &[],
                        cancel,
                    );
                    break;
                }
                Ok(n) => {
                    if se_proc::pty_bridge::write_frame_cancellable(
                        &mut stream,
                        PTY_BRIDGE_TAG_DATA,
                        &pty_buf[..n],
                        cancel,
                    )
                    .is_err()
                    {
                        disconnected = true;
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(_) => {
                    let _ = se_proc::pty_bridge::write_frame_cancellable(
                        &mut stream,
                        PTY_BRIDGE_TAG_EOF,
                        &[],
                        cancel,
                    );
                    break;
                }
            }
        }
        if sock_ready {
            match se_proc::pty_bridge::read_frame_cancellable(&mut stream, &mut frame_buf, cancel) {
                Ok(Some(PTY_BRIDGE_TAG_DATA)) => {
                    if !frame_buf.is_empty()
                        && se_proc::pty_bridge::write_all_cancellable(
                            master_fd,
                            &mut master,
                            &frame_buf,
                            cancel,
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Some(PTY_BRIDGE_TAG_RESIZE)) if frame_buf.len() == 4 => {
                    let cols = u16::from_be_bytes([frame_buf[0], frame_buf[1]]).max(1);
                    let rows = u16::from_be_bytes([frame_buf[2], frame_buf[3]]).max(1);
                    let _ = se_proc::pty_bridge::set_winsize(master_fd, cols, rows);
                }
                Ok(Some(PTY_BRIDGE_TAG_EOF)) | Ok(None) | Err(_) => {
                    disconnected = true;
                    break;
                }
                Ok(Some(_)) => {}
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    drop(master);
    drop(launcher);
    if disconnected && !cancel.load(Ordering::Acquire) {
        viewer_disconnected.store(true, Ordering::Release);
        if let Some(wake) = wake {
            wake.event.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn desktop_env_allowlist_strips_host_and_provider_secrets() {
        let input = vec![
            (
                OsString::from("WAYLAND_DISPLAY"),
                OsString::from("wayland-0"),
            ),
            (OsString::from("DISPLAY"), OsString::from(":0")),
            (
                OsString::from("XDG_SESSION_TYPE"),
                OsString::from("wayland"),
            ),
            (OsString::from("LC_CTYPE"), OsString::from("en_US.UTF-8")),
            (OsString::from("SE_SESSION"), OsString::from("secret-token")),
            (
                OsString::from("ANTHROPIC_API_KEY"),
                OsString::from("sk-fake"),
            ),
            (
                OsString::from("OPENAI_API_KEY"),
                OsString::from("sk-fake-2"),
            ),
        ];
        let kept = desktop_env_allowlist(input);
        let keys: Vec<String> = kept
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(keys.contains(&"WAYLAND_DISPLAY".to_owned()));
        assert!(keys.contains(&"DISPLAY".to_owned()));
        assert!(keys.contains(&"XDG_SESSION_TYPE".to_owned()));
        assert!(keys.contains(&"LC_CTYPE".to_owned()));
        assert!(!keys.contains(&"SE_SESSION".to_owned()));
        assert!(!keys.contains(&"ANTHROPIC_API_KEY".to_owned()));
        assert!(!keys.contains(&"OPENAI_API_KEY".to_owned()));
    }

    #[test]
    fn poll_reap_launcher_reaps_exited_handoff_child_without_zombie()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let child = Command::new("/bin/sh").args(["-c", "exit 0"]).spawn()?;
        let mut slot = Some(child);
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot.is_some() && Instant::now() < deadline {
            poll_reap_launcher(&mut slot);
            if slot.is_some() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(slot.is_none(), "handoff child was not reaped cleanly");
        Ok(())
    }

    fn run_test_bridge_client(
        sock_path: PathBuf,
        good_token: [u8; 32],
    ) -> std::result::Result<Vec<u8>, String> {
        let cancel = AtomicBool::new(false);
        let mut bad = UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
        let mut bad_hs = [0u8; PTY_BRIDGE_HANDSHAKE_LEN];
        bad_hs[0] = good_token[0] ^ 0xff;
        bad_hs[32..34].copy_from_slice(&80u16.to_be_bytes());
        bad_hs[34..36].copy_from_slice(&24u16.to_be_bytes());
        bad.write_all(&bad_hs).map_err(|e| e.to_string())?;
        drop(bad);

        let mut conn = UnixStream::connect(&sock_path).map_err(|e| e.to_string())?;
        let mut hs = [0u8; PTY_BRIDGE_HANDSHAKE_LEN];
        hs[..32].copy_from_slice(&good_token);
        hs[32..34].copy_from_slice(&132u16.to_be_bytes());
        hs[34..36].copy_from_slice(&43u16.to_be_bytes());
        conn.write_all(&hs).map_err(|e| e.to_string())?;

        let mut resize = [0u8; 4];
        resize[0..2].copy_from_slice(&100u16.to_be_bytes());
        resize[2..4].copy_from_slice(&30u16.to_be_bytes());
        se_proc::pty_bridge::write_frame_cancellable(
            &mut conn,
            PTY_BRIDGE_TAG_RESIZE,
            &resize,
            &cancel,
        )
        .map_err(|e| e.to_string())?;
        se_proc::pty_bridge::write_frame_cancellable(
            &mut conn,
            PTY_BRIDGE_TAG_DATA,
            b"hello-pty\n",
            &cancel,
        )
        .map_err(|e| e.to_string())?;

        let mut received = Vec::new();
        let mut buf = Vec::new();
        while let Some(tag) =
            se_proc::pty_bridge::read_frame_cancellable(&mut conn, &mut buf, &cancel)
                .map_err(|e| e.to_string())?
        {
            if tag == PTY_BRIDGE_TAG_DATA {
                received.extend_from_slice(&buf);
                if received.windows(10).any(|w| w == b"from-slave") {
                    se_proc::pty_bridge::write_frame_cancellable(
                        &mut conn,
                        PTY_BRIDGE_TAG_EOF,
                        &[],
                        &cancel,
                    )
                    .map_err(|e| e.to_string())?;
                    break;
                }
            } else if tag == PTY_BRIDGE_TAG_EOF {
                break;
            }
        }
        Ok(received)
    }

    #[test]
    fn pty_bridge_verifies_token_pumps_io_resizes_and_tears_down()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let pair = open_pty_pair()?;
        let prepared = prepare_bridge_listener()?;
        let sock_path = prepared.dir.path().join(PTY_BRIDGE_SOCK_FILE);
        let token_path = prepared.dir.path().join(PTY_BRIDGE_TOKEN_FILE);
        let token_hex = fs::read_to_string(&token_path)?;
        assert_eq!(token_hex.len(), 64);

        let client_sock = sock_path.clone();
        let good_token = prepared.token;
        let client = std::thread::spawn(move || run_test_bridge_client(client_sock, good_token));

        let mut no_launcher = LauncherGuard(None);
        let (stream, cols, rows) = accept_verified(
            &prepared,
            &mut no_launcher,
            Instant::now() + Duration::from_secs(5),
            "test",
        )?;
        assert_eq!((cols, rows), (132, 43));
        se_proc::pty_bridge::set_winsize(pair.master.as_raw_fd(), cols, rows)?;
        assert_eq!(
            se_proc::pty_bridge::read_winsize(pair.slave.as_raw_fd())?,
            (132, 43)
        );
        let _ = fs::remove_file(&token_path);
        let _ = fs::remove_file(&sock_path);
        assert!(!token_path.exists());
        assert!(!sock_path.exists());

        se_proc::pty_bridge::set_nonblocking(pair.master.as_raw_fd())?;
        stream.set_nonblocking(true)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let disconnected = Arc::new(AtomicBool::new(false));
        let pump_cancel = Arc::clone(&cancel);
        let pump_disconnected = Arc::clone(&disconnected);
        let master = pair.master;
        let pump = std::thread::spawn(move || {
            pump_loop(
                master,
                stream,
                LauncherGuard(None),
                &pump_cancel,
                &pump_disconnected,
                None,
            );
        });

        let mut slave = pair.slave;
        let mut line = [0u8; 64];
        let n = slave.read(&mut line)?;
        assert!(
            std::str::from_utf8(&line[..n])?.contains("hello-pty"),
            "slave did not receive bridged input"
        );
        assert_eq!(
            se_proc::pty_bridge::read_winsize(slave.as_raw_fd())?,
            (100, 30)
        );
        slave.write_all(b"from-slave\n")?;
        slave.flush()?;

        let got = client.join().map_err(|_| "client thread panicked")??;
        assert!(got.windows(10).any(|w| w == b"from-slave"));
        pump.join().map_err(|_| "pump thread panicked")?;
        assert!(
            disconnected.load(Ordering::Acquire),
            "viewer EOF must signal lifecycle disconnect"
        );
        Ok(())
    }
}
