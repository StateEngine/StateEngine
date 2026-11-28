//! Safe Unix PTY, peer-UID, poll, termios, and SIGWINCH primitives for the
//! contained desktop terminal PTY bridge. All `unsafe` FFI stays isolated here
//! so `se-proc` and `se-host` remain `#![forbid(unsafe_code)]`.
#![cfg(unix)]

use std::{
    ffi::{CStr, CString, OsStr},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicI32, Ordering},
};

pub const PTY_BRIDGE_TAG_DATA: u8 = 0x01;
pub const PTY_BRIDGE_TAG_RESIZE: u8 = 0x02;
pub const PTY_BRIDGE_TAG_EOF: u8 = 0x03;
pub const PTY_BRIDGE_MAX_CHUNK: usize = 16 * 1024;

pub struct PtyPair {
    pub master: File,
    pub slave: File,
    pub slave_path: PathBuf,
}

/// Allocate one private close-on-exec PTY `(master, slave)` pair without
/// acquiring a controlling terminal in the host process.
pub fn open_pty_pair() -> io::Result<PtyPair> {
    // SAFETY: posix_openpt allocates a fresh private close-on-exec master FD.
    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: newly allocated owned descriptor.
    let master = unsafe { File::from_raw_fd(master_fd) };
    // SAFETY: master is a valid live PTY master FD.
    if unsafe { libc::grantpt(master.as_raw_fd()) < 0 || libc::unlockpt(master.as_raw_fd()) < 0 } {
        return Err(io::Error::last_os_error());
    }
    let slave_cstr = pty_slave_name(master.as_raw_fd())?;
    let slave_path = PathBuf::from(OsStr::from_bytes(slave_cstr.as_bytes()));
    // SAFETY: NUL-terminated slave path opened without acquiring ctty in host.
    let slave_fd = unsafe {
        libc::open(
            slave_cstr.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: newly allocated owned descriptor.
    let slave = unsafe { File::from_raw_fd(slave_fd) };
    Ok(PtyPair {
        master,
        slave,
        slave_path,
    })
}

fn pty_slave_name(master_fd: RawFd) -> io::Result<CString> {
    #[cfg(target_os = "linux")]
    {
        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: bounded buffer with exact length passed to ptsname_r.
        let rc = unsafe { libc::ptsname_r(master_fd, buf.as_mut_ptr(), buf.len()) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        // SAFETY: ptsname_r NUL-terminates buf on success.
        Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }.to_owned())
    }
    #[cfg(not(target_os = "linux"))]
    {
        static PTSNAME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = PTSNAME_LOCK
            .lock()
            .map_err(|_| io::Error::other("ptsname lock poisoned"))?;
        // SAFETY: serialized via PTSNAME_LOCK; ptr copied immediately before release.
        let ptr = unsafe { libc::ptsname(master_fd) };
        if ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: non-null NUL-terminated string returned by ptsname.
        Ok(unsafe { CStr::from_ptr(ptr) }.to_owned())
    }
}

/// Verify that the connected Unix socket peer has the same effective UID as us.
pub fn peer_uid_matches(stream: &UnixStream) -> bool {
    // SAFETY: geteuid is infallible.
    let expected = unsafe { libc::geteuid() };
    #[cfg(target_os = "linux")]
    {
        // SAFETY: libc::ucred is POD and filled by getsockopt(SO_PEERCRED) below.
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: live Unix socket FD and exact ucred output buffer.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        rc == 0 && cred.uid == expected
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: live Unix socket FD and valid uid/gid outputs.
        let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
        rc == 0 && uid == expected
    }
}

pub fn current_euid() -> u32 {
    // SAFETY: geteuid is infallible.
    unsafe { libc::geteuid() }
}

pub fn open_nofollow_readonly(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

pub fn set_winsize(master_fd: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: live PTY master FD and initialized winsize struct.
    unsafe {
        let _ = libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
    }
}

pub fn read_winsize(fd: RawFd) -> io::Result<(u16, u16)> {
    // SAFETY: winsize is POD; ioctl initializes it.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: live FD and initialized winsize output.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((ws.ws_col, ws.ws_row))
}

pub fn current_stdin_winsize() -> (u16, u16) {
    match read_winsize(libc::STDIN_FILENO) {
        Ok((cols, rows)) if cols > 0 && rows > 0 => (cols, rows),
        _ => (120, 40),
    }
}

pub fn poll_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: valid single pollfd and bounded timeout.
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(rc > 0)
}

pub fn poll_two(fd0: RawFd, fd1: RawFd, timeout_ms: i32) -> io::Result<(bool, bool)> {
    let mut fds = [
        libc::pollfd {
            fd: fd0,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: fd1,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: two live FDs and bounded timeout.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok((false, false));
        }
        return Err(err);
    }
    let mask = libc::POLLIN | libc::POLLHUP | libc::POLLERR;
    Ok(((fds[0].revents & mask) != 0, (fds[1].revents & mask) != 0))
}

static SIGWINCH_PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    let fd = SIGWINCH_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: write(2) is async-signal-safe; nonblocking self-pipe wakeup.
        unsafe {
            let _ = libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

struct TermiosGuard {
    fd: RawFd,
    saved: libc::termios,
    active: bool,
}

impl TermiosGuard {
    fn enter_raw(fd: RawFd) -> Self {
        // SAFETY: termios is POD; tcgetattr initializes it.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: live tty FD check.
        if unsafe { libc::isatty(fd) != 1 || libc::tcgetattr(fd, &mut saved) < 0 } {
            return Self {
                fd,
                saved,
                active: false,
            };
        }
        let mut raw = saved;
        // SAFETY: cfmakeraw operates on our local termios copy.
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        // SAFETY: live tty FD and initialized raw termios.
        let active = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) == 0 };
        Self { fd, saved, active }
    }
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: restore saved original termios cleanly on exit.
            unsafe {
                let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
            }
        }
    }
}

struct SigwinchPipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl SigwinchPipe {
    fn install() -> io::Result<Self> {
        let mut fds = [-1i32; 2];
        // SAFETY: pipe creates two new descriptors.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        for &fd in &fds {
            // SAFETY: set CLOEXEC and NONBLOCK on our freshly created pipe ends.
            unsafe {
                let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }
        SIGWINCH_PIPE_W.store(fds[1], Ordering::Release);
        // SAFETY: install async-signal-safe SIGWINCH handler with SA_RESTART.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_sigwinch as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let _ = libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }
}

impl Drop for SigwinchPipe {
    fn drop(&mut self) {
        SIGWINCH_PIPE_W.store(-1, Ordering::Release);
        // SAFETY: close owned pipe descriptors.
        unsafe {
            let _ = libc::close(self.read_fd);
            let _ = libc::close(self.write_fd);
        }
    }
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

/// Put controlling tty in raw mode (with RAII restore), install SIGWINCH
/// self-pipe, and pump framed stdin/stdout/resize over `stream` until EOF.
pub fn run_tty_attach_loop(stream: &mut UnixStream) -> io::Result<()> {
    let _raw = TermiosGuard::enter_raw(libc::STDIN_FILENO);
    let sigwinch = SigwinchPipe::install()?;
    let sock_fd = stream.as_raw_fd();
    let mut in_buf = vec![0u8; PTY_BRIDGE_MAX_CHUNK];
    let mut frame_buf = Vec::with_capacity(4096);
    let mut stdout = io::stdout();

    loop {
        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sock_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sigwinch.read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: three live FDs; -1 blocks until any event or signal.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if fds[2].revents & libc::POLLIN != 0 {
            let mut drain = [0u8; 64];
            // SAFETY: nonblocking drain of self-pipe.
            while unsafe { libc::read(sigwinch.read_fd, drain.as_mut_ptr().cast(), drain.len()) }
                > 0
            {}
            let (cols, rows) = current_stdin_winsize();
            let mut payload = [0u8; 4];
            payload[0..2].copy_from_slice(&cols.to_be_bytes());
            payload[2..4].copy_from_slice(&rows.to_be_bytes());
            if write_frame(stream, PTY_BRIDGE_TAG_RESIZE, &payload).is_err() {
                break;
            }
        }
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            // SAFETY: read raw bytes from stdin into initialized buffer.
            let n =
                unsafe { libc::read(libc::STDIN_FILENO, in_buf.as_mut_ptr().cast(), in_buf.len()) };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = write_frame(stream, PTY_BRIDGE_TAG_EOF, &[]);
                break;
            }
            if write_frame(stream, PTY_BRIDGE_TAG_DATA, &in_buf[..n as usize]).is_err() {
                break;
            }
        }
        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            match read_frame(stream, &mut frame_buf) {
                Ok(Some(PTY_BRIDGE_TAG_DATA)) => {
                    if !frame_buf.is_empty()
                        && (stdout.write_all(&frame_buf).is_err() || stdout.flush().is_err())
                    {
                        break;
                    }
                }
                Ok(Some(PTY_BRIDGE_TAG_EOF)) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
    }
    Ok(())
}
