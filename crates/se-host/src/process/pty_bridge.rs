//! Contained Unix PTY bridge for modern desktop terminals (Linux Wayland/X11 & macOS).
//!
//! 100% safe Rust — all low-level PTY, `poll`, `SO_PEERCRED`/`getpeereid`, and
//! `TIOCSWINSZ` FFI lives in `se_proc::pty_bridge` (`se-native-proc`).
#![cfg(unix)]

use super::window::TerminalViewer;
pub use se_proc::pty_bridge::{
    PTY_BRIDGE_MAX_CHUNK, PTY_BRIDGE_TAG_DATA, PTY_BRIDGE_TAG_EOF, PTY_BRIDGE_TAG_RESIZE, PtyPair,
};
use se_types::{Result, SeError};
use std::{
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
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const PTY_BRIDGE_HANDSHAKE_LEN: usize = 36;
pub const PTY_BRIDGE_TOKEN_FILE: &str = "t";
pub const PTY_BRIDGE_SOCK_FILE: &str = "s";

pub(crate) struct PtyBridgeHandle {
    cancel: Arc<AtomicBool>,
    task: Option<std::thread::JoinHandle<()>>,
}

impl Drop for PtyBridgeHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.task.take();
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

pub(super) struct ResolvedWindowPty {
    pub spec: Option<se_proc::WindowSpec>,
    pub pty: Option<(TerminalViewer, PtyPair)>,
}

pub(super) fn resolve_window_pty(
    selected: Option<super::window::SelectedWindow>,
) -> Result<ResolvedWindowPty> {
    let Some(sel) = selected else {
        return Ok(ResolvedWindowPty {
            spec: None,
            pty: None,
        });
    };
    let Some(viewer) = sel.viewer else {
        return Ok(ResolvedWindowPty {
            spec: Some(sel.spec),
            pty: None,
        });
    };
    let pair = open_pty_pair()?;
    let spec = match sel.spec {
        se_proc::WindowSpec::UnixPtyBridgeWithBackend { .. } => {
            se_proc::WindowSpec::UnixPtyBridgeWithBackend {
                slave_path: pair.slave_path.clone(),
            }
        }
        other => other,
    };
    Ok(ResolvedWindowPty {
        spec: Some(spec),
        pty: Some((viewer, pair)),
    })
}

pub(super) async fn start_pty_for_launch(
    coordinator: &super::LaunchCoordinator,
    work: &mut super::owned::Work,
    prepared: se_proc::PreparedLaunch,
    pty: Option<(TerminalViewer, PtyPair)>,
    provider_pipes: bool,
    agent_name: String,
    deadline: &crate::client::lease::Deadline,
) -> Result<(se_proc::PreparedLaunch, Option<File>)> {
    let Some((viewer, pair)) = pty else {
        return Ok((prepared, None));
    };
    let (native_ref, at) = (coordinator.native.clone(), deadline.at());
    let (prepared, handle, hold) = coordinator
        .on_pool(deadline, move || {
            let (handle, hold) = bind_and_start_bridge(
                &native_ref,
                &prepared,
                provider_pipes,
                &viewer,
                pair,
                &agent_name,
                at,
            )?;
            Ok((prepared, handle, hold))
        })
        .await?;
    work.pty_bridge = Some(handle);
    Ok((prepared, hold))
}

pub(crate) fn bind_and_start_bridge(
    native: &se_proc::NativeProcessRuntime,
    prepared: &se_proc::PreparedLaunch,
    provider_pipes: bool,
    viewer: &TerminalViewer,
    pair: PtyPair,
    agent_name: &str,
    deadline: Instant,
) -> Result<(PtyBridgeHandle, Option<File>)> {
    use se_proc::ProcessRuntime as _;
    let hold = if !provider_pipes {
        let dup = || {
            pair.slave
                .try_clone()
                .map_err(|e| se_core::scope::unreadable("PTY slave dup", &e.to_string()))
        };
        let stdio = se_proc::StandardIo {
            stdin: Some(dup()?),
            stdout: Some(dup()?),
            stderr: Some(dup()?),
        };
        native
            .bind_stdio(prepared, stdio)
            .map_err(|e| super::error("PTY slave binding", e))?;
        None
    } else {
        Some(pair.slave)
    };
    let title = format!("StateEngine: {agent_name}");
    let se_exe = std::env::current_exe()
        .map_err(|e| se_core::scope::unreadable("current executable", &e.to_string()))?;
    let handle = start_bridge(pair.master, viewer, &title, &se_exe, deadline)?;
    Ok((handle, hold))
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
    viewer: &TerminalViewer,
    title: &str,
    se_exe: &Path,
    deadline: Instant,
) -> Result<PtyBridgeHandle> {
    let prepared = prepare_bridge_listener()?;
    spawn_viewer(viewer, se_exe, prepared.dir.path(), title)?;
    let (stream, cols, rows) = accept_verified(&prepared, deadline, viewer.display_name())?;
    let _ = fs::remove_file(prepared.dir.path().join(PTY_BRIDGE_TOKEN_FILE));
    let _ = fs::remove_file(prepared.dir.path().join(PTY_BRIDGE_SOCK_FILE));
    se_proc::pty_bridge::set_winsize(master.as_raw_fd(), cols, rows);

    let cancel = Arc::new(AtomicBool::new(false));
    let pump_cancel = Arc::clone(&cancel);
    let dir = prepared.dir;
    let task = std::thread::Builder::new()
        .name("se-pty-bridge".into())
        .spawn(move || {
            pump_loop(master, stream, &pump_cancel);
            drop(dir);
        })
        .map_err(|e| se_core::scope::unreadable("PTY bridge pump thread", &e.to_string()))?;
    Ok(PtyBridgeHandle {
        cancel,
        task: Some(task),
    })
}

fn spawn_viewer(
    viewer: &TerminalViewer,
    se_exe: &Path,
    bridge_dir: &Path,
    title: &str,
) -> Result<()> {
    let (program, args) = viewer.build_command(se_exe, bridge_dir, title)?;
    let mut cmd = Command::new(&program);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in [
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "DISPLAY",
        "XAUTHORITY",
        "HOME",
        "PATH",
        "USER",
        "LANG",
        "LC_ALL",
        "TERM",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.spawn().map_err(|e| {
        SeError::new(se_types::Detail::WindowUnavailable(
            se_types::details::WindowUnavailable {
                tried: vec![format!("{} failed to spawn: {e}", program.display())],
            },
        ))
    })?;
    Ok(())
}

fn accept_verified(
    prepared: &PreparedBridge,
    deadline: Instant,
    viewer_name: &str,
) -> Result<(UnixStream, u16, u16)> {
    let listen_fd = prepared.listener.as_raw_fd();
    loop {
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
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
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
        let read_budget = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5));
        if read_budget.is_zero() {
            continue;
        }
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(read_budget));
        let mut hs = [0u8; PTY_BRIDGE_HANDSHAKE_LEN];
        if stream.read_exact(&mut hs).is_err() {
            continue;
        }
        if !constant_time_eq(&hs[..32], &prepared.token) {
            continue;
        }
        let cols = u16::from_be_bytes([hs[32], hs[33]]).max(20);
        let rows = u16::from_be_bytes([hs[34], hs[35]]).max(5);
        let _ = stream.set_read_timeout(None);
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

fn write_frame(stream: &mut UnixStream, tag: u8, payload: &[u8]) -> io::Result<()> {
    let mut header = [0u8; 5];
    header[0] = tag;
    header[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    stream.write_all(&header)?;
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    Ok(())
}

fn read_frame(stream: &mut UnixStream, buf: &mut Vec<u8>) -> io::Result<Option<u8>> {
    let mut header = [0u8; 5];
    match stream.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let tag = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > PTY_BRIDGE_MAX_CHUNK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized PTY bridge frame",
        ));
    }
    buf.resize(len, 0);
    if len > 0 {
        stream.read_exact(buf)?;
    }
    Ok(Some(tag))
}

fn pump_loop(mut master: File, mut stream: UnixStream, cancel: &AtomicBool) {
    let master_fd = master.as_raw_fd();
    let stream_fd = stream.as_raw_fd();
    let mut pty_buf = vec![0u8; PTY_BRIDGE_MAX_CHUNK];
    let mut frame_buf = Vec::with_capacity(4096);

    while !cancel.load(Ordering::Acquire) {
        let Ok((pty_ready, sock_ready)) = se_proc::pty_bridge::poll_two(master_fd, stream_fd, 250)
        else {
            break;
        };
        if pty_ready {
            match master.read(&mut pty_buf) {
                Ok(0) => {
                    let _ = write_frame(&mut stream, PTY_BRIDGE_TAG_EOF, &[]);
                    break;
                }
                Ok(n) => {
                    if write_frame(&mut stream, PTY_BRIDGE_TAG_DATA, &pty_buf[..n]).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    let _ = write_frame(&mut stream, PTY_BRIDGE_TAG_EOF, &[]);
                    break;
                }
            }
        }
        if sock_ready {
            match read_frame(&mut stream, &mut frame_buf) {
                Ok(Some(PTY_BRIDGE_TAG_DATA)) => {
                    if !frame_buf.is_empty() && master.write_all(&frame_buf).is_err() {
                        break;
                    }
                }
                Ok(Some(PTY_BRIDGE_TAG_RESIZE)) if frame_buf.len() == 4 => {
                    let cols = u16::from_be_bytes([frame_buf[0], frame_buf[1]]).max(1);
                    let rows = u16::from_be_bytes([frame_buf[2], frame_buf[3]]).max(1);
                    se_proc::pty_bridge::set_winsize(master_fd, cols, rows);
                }
                Ok(Some(PTY_BRIDGE_TAG_EOF)) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    drop(master);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pty_bridge_verifies_token_pumps_io_resizes_and_tears_down()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let pair = open_pty_pair()?;
        let prepared = prepare_bridge_listener()?;
        let sock_path = prepared.dir.path().join(PTY_BRIDGE_SOCK_FILE);
        let token_path = prepared.dir.path().join(PTY_BRIDGE_TOKEN_FILE);
        let token_hex = fs::read_to_string(&token_path)?;
        assert_eq!(token_hex.len(), 64);

        let bad_sock = sock_path.clone();
        let good_sock = sock_path.clone();
        let good_token = prepared.token;

        let client = std::thread::spawn(move || -> std::result::Result<Vec<u8>, String> {
            let mut bad = UnixStream::connect(&bad_sock).map_err(|e| e.to_string())?;
            let mut bad_hs = [0u8; PTY_BRIDGE_HANDSHAKE_LEN];
            bad_hs[0] = good_token[0] ^ 0xff;
            bad_hs[32..34].copy_from_slice(&80u16.to_be_bytes());
            bad_hs[34..36].copy_from_slice(&24u16.to_be_bytes());
            bad.write_all(&bad_hs).map_err(|e| e.to_string())?;
            drop(bad);

            let mut conn = UnixStream::connect(&good_sock).map_err(|e| e.to_string())?;
            let mut hs = [0u8; PTY_BRIDGE_HANDSHAKE_LEN];
            hs[..32].copy_from_slice(&good_token);
            hs[32..34].copy_from_slice(&132u16.to_be_bytes());
            hs[34..36].copy_from_slice(&43u16.to_be_bytes());
            conn.write_all(&hs).map_err(|e| e.to_string())?;

            let mut resize = [0u8; 4];
            resize[0..2].copy_from_slice(&100u16.to_be_bytes());
            resize[2..4].copy_from_slice(&30u16.to_be_bytes());
            write_frame(&mut conn, PTY_BRIDGE_TAG_RESIZE, &resize).map_err(|e| e.to_string())?;
            write_frame(&mut conn, PTY_BRIDGE_TAG_DATA, b"hello-pty\n")
                .map_err(|e| e.to_string())?;

            let mut received = Vec::new();
            let mut buf = Vec::new();
            while let Some(tag) = read_frame(&mut conn, &mut buf).map_err(|e| e.to_string())? {
                if tag == PTY_BRIDGE_TAG_DATA {
                    received.extend_from_slice(&buf);
                    if received.windows(10).any(|w| w == b"from-slave") {
                        write_frame(&mut conn, PTY_BRIDGE_TAG_EOF, &[])
                            .map_err(|e| e.to_string())?;
                        break;
                    }
                } else if tag == PTY_BRIDGE_TAG_EOF {
                    break;
                }
            }
            Ok(received)
        });

        let (stream, cols, rows) =
            accept_verified(&prepared, Instant::now() + Duration::from_secs(5), "test")?;
        assert_eq!((cols, rows), (132, 43));
        se_proc::pty_bridge::set_winsize(pair.master.as_raw_fd(), cols, rows);
        assert_eq!(
            se_proc::pty_bridge::read_winsize(pair.slave.as_raw_fd())?,
            (132, 43)
        );
        let _ = fs::remove_file(&token_path);
        let _ = fs::remove_file(&sock_path);
        assert!(!token_path.exists());
        assert!(!sock_path.exists());

        let cancel = Arc::new(AtomicBool::new(false));
        let pump_cancel = Arc::clone(&cancel);
        let master = pair.master;
        let pump = std::thread::spawn(move || pump_loop(master, stream, &pump_cancel));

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
        Ok(())
    }
}
