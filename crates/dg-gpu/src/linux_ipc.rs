//! Linux Unix-domain-socket FD handoff for zero-copy GPU canvas sharing.
//!
//! Unlike macOS (`IOSurfaceID`) or Windows (named DXGI shared NT handles),
//! Linux GPU memory handles (`VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT`
//! / DMA-BUF) are file descriptors that cannot be looked up by global integer
//! ID across processes — they must be passed via `SCM_RIGHTS` over a Unix
//! domain socket.
//!
//! Architecture:
//!   - Sidecar binds `/tmp/dragonglass-<session>.sock` via `CanvasServer`.
//!   - Plugin connects via `CanvasClient` once its GLX render thread has read
//!     `GL_DEVICE_UUID_EXT` and sends that 16-byte UUID as the handshake.
//!   - Sidecar selects the Vulkan physical device matching that UUID (so
//!     `GL_EXT_memory_object_fd` import is guaranteed spec-compliant and never
//!     mismatches drivers) and sends a `CanvasDescriptor` + `SCM_RIGHTS` FD on
//!     connect and on every resize.
//!   - Per-frame signaling still rides the existing 4096-byte SHM header
//!     (`io_surface_id` = `canvas_id`, `io_surface_gen` bumped per frame), so
//!     no FDs cross the socket in steady state.

use std::io::{self, Read, Write};
use std::mem::{size_of, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CANVAS_MSG_MAGIC: u32 = 0x4341_4E56; // "CANV"

pub const CANVAS_STATUS_OK: u32 = 0;
pub const CANVAS_STATUS_UUID_MISMATCH: u32 = 1;
pub const CANVAS_STATUS_ERROR: u32 = 2;

pub const CANVAS_TILING_OPTIMAL: u32 = 0;
pub const CANVAS_TILING_LINEAR: u32 = 1;

pub const CANVAS_TRANSPORT_GPU_OPAQUE_FD: u32 = 0;
pub const CANVAS_TRANSPORT_CPU_SHM_FD: u32 = 1;

/// Sentinel handshake UUID sent by the plugin when it explicitly wants the CPU
/// SHM fallback (e.g. driver lacks `GL_EXT_memory_object_fd`, GL UUID
/// unavailable, or `DRAGONGLASS_FORCE_CPU=1`).
pub const CPU_FALLBACK_UUID: [u8; 16] = [0xFF; 16];

/// Fixed-size wire message describing a shared canvas allocation.
/// When `status == CANVAS_STATUS_OK`, accompanied by 1 FD in `SCM_RIGHTS`:
///   - `CANVAS_TRANSPORT_GPU_OPAQUE_FD`: Vulkan `OPAQUE_FD` memory handle.
///   - `CANVAS_TRANSPORT_CPU_SHM_FD`: anonymous double-buffered RGBA8 `memfd`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasDescriptor {
    pub magic: u32,
    pub status: u32,
    pub transport: u32,
    pub canvas_id: u32,
    pub width: u32,
    pub height: u32,
    pub alloc_size: u64,
    pub tiling: u32,
    pub dedicated: u32,
    pub device_uuid: [u8; 16],
}

impl CanvasDescriptor {
    pub fn ok(
        canvas_id: u32,
        width: u32,
        height: u32,
        alloc_size: u64,
        tiling: u32,
        dedicated: bool,
        device_uuid: [u8; 16],
    ) -> Self {
        Self {
            magic: CANVAS_MSG_MAGIC,
            status: CANVAS_STATUS_OK,
            transport: CANVAS_TRANSPORT_GPU_OPAQUE_FD,
            canvas_id,
            width,
            height,
            alloc_size,
            tiling,
            dedicated: if dedicated { 1 } else { 0 },
            device_uuid,
        }
    }

    pub fn cpu_shm(canvas_id: u32, width: u32, height: u32, total_bytes: u64) -> Self {
        Self {
            magic: CANVAS_MSG_MAGIC,
            status: CANVAS_STATUS_OK,
            transport: CANVAS_TRANSPORT_CPU_SHM_FD,
            canvas_id,
            width,
            height,
            alloc_size: total_bytes,
            tiling: 0,
            dedicated: 0,
            device_uuid: CPU_FALLBACK_UUID,
        }
    }

    pub fn error(status: u32, device_uuid: [u8; 16]) -> Self {
        Self {
            magic: CANVAS_MSG_MAGIC,
            status,
            transport: CANVAS_TRANSPORT_GPU_OPAQUE_FD,
            canvas_id: 0,
            width: 0,
            height: 0,
            alloc_size: 0,
            tiling: 0,
            dedicated: 0,
            device_uuid,
        }
    }
}

/// Session-scoped Unix socket path mirroring `dg_shm::shm_path_for_session`.
pub fn canvas_socket_path(session_id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("dragonglass-{session_id}.sock"))
}

/// Duplicate a file descriptor with `FD_CLOEXEC`.
pub fn dup_fd(fd: RawFd) -> io::Result<OwnedFd> {
    let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

/// Send a `CanvasDescriptor` and optional FD over a connected Unix stream socket.
pub fn send_descriptor(
    sock_fd: RawFd,
    desc: &CanvasDescriptor,
    fd: Option<RawFd>,
) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: desc as *const CanvasDescriptor as *mut libc::c_void,
        iov_len: size_of::<CanvasDescriptor>(),
    };

    // Properly aligned control message buffer for one RawFd.
    #[repr(C)]
    union CmsgBuf {
        _align: libc::cmsghdr,
        buf: [u8; 64],
    }
    let mut cmsg_buf = CmsgBuf { buf: [0u8; 64] };

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

    if let Some(raw_fd) = fd {
        let space = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) } as usize;
        assert!(space <= 64);
        msg.msg_control = unsafe { cmsg_buf.buf.as_mut_ptr() as *mut libc::c_void };
        msg.msg_controllen = space as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            std::ptr::copy_nonoverlapping(
                &raw_fd as *const RawFd as *const u8,
                libc::CMSG_DATA(cmsg),
                size_of::<RawFd>(),
            );
        }
    }

    let n = unsafe { libc::sendmsg(sock_fd, &msg, libc::MSG_NOSIGNAL) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != size_of::<CanvasDescriptor>() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            format!("short sendmsg: {n} != {}", size_of::<CanvasDescriptor>()),
        ));
    }
    Ok(())
}

/// Receive a `CanvasDescriptor` and optional FD from a connected Unix stream socket.
/// Returns `Ok(None)` on clean EOF.
pub fn recv_descriptor(sock_fd: RawFd) -> io::Result<Option<(CanvasDescriptor, Option<OwnedFd>)>> {
    let mut desc = MaybeUninit::<CanvasDescriptor>::zeroed();
    let mut iov = libc::iovec {
        iov_base: desc.as_mut_ptr() as *mut libc::c_void,
        iov_len: size_of::<CanvasDescriptor>(),
    };

    #[repr(C)]
    union CmsgBuf {
        _align: libc::cmsghdr,
        buf: [u8; 64],
    }
    let mut cmsg_buf = CmsgBuf { buf: [0u8; 64] };

    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { cmsg_buf.buf.as_mut_ptr() as *mut libc::c_void };
    msg.msg_controllen = 64 as _;

    let n = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_WAITALL) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n == 0 {
        return Ok(None);
    }
    if n as usize != size_of::<CanvasDescriptor>() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("short recvmsg: {n} != {}", size_of::<CanvasDescriptor>()),
        ));
    }

    let mut received_fd: Option<OwnedFd> = None;
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let mut raw_fd: RawFd = -1;
                std::ptr::copy_nonoverlapping(
                    libc::CMSG_DATA(cmsg),
                    &mut raw_fd as *mut RawFd as *mut u8,
                    size_of::<RawFd>(),
                );
                if raw_fd >= 0 {
                    received_fd = Some(OwnedFd::from_raw_fd(raw_fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    let desc = unsafe { desc.assume_init() };
    if desc.magic != CANVAS_MSG_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad canvas descriptor magic: 0x{:08x}", desc.magic),
        ));
    }
    Ok(Some((desc, received_fd)))
}

// ---------------------------------------------------------------------------
// Server (sidecar side)
// ---------------------------------------------------------------------------

struct ServerInner {
    current: Option<(CanvasDescriptor, OwnedFd)>,
    client: Option<UnixStream>,
    requested_uuid: Option<[u8; 16]>,
    uuid_dirty: bool,
}

/// Sidecar-side Unix domain socket server that hands canvas FDs to the plugin.
pub struct CanvasServer {
    path: PathBuf,
    inner: Arc<Mutex<ServerInner>>,
    stop: Arc<AtomicBool>,
}

impl CanvasServer {
    pub fn bind(path: &Path) -> io::Result<Self> {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        listener.set_nonblocking(true)?;

        let inner = Arc::new(Mutex::new(ServerInner {
            current: None,
            client: None,
            requested_uuid: None,
            uuid_dirty: false,
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let inner_bg = Arc::clone(&inner);
        let stop_bg = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("dg-canvas-ipc".into())
            .spawn(move || accept_loop(listener, inner_bg, stop_bg))?;

        Ok(Self {
            path: path.to_path_buf(),
            inner,
            stop,
        })
    }

    /// Publish a new canvas allocation (startup or resize). Sends the FD
    /// immediately to any connected plugin client, and caches it for future
    /// connects/reconnects.
    pub fn publish_canvas(&self, desc: CanvasDescriptor, fd: OwnedFd) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some(ref client) = guard.client {
            if let Err(e) = send_descriptor(client.as_raw_fd(), &desc, Some(fd.as_raw_fd())) {
                eprintln!("[dg-gpu] canvas ipc send failed ({e}); dropping client");
                guard.client = None;
            }
        }
        guard.current = Some((desc, fd));
    }

    /// Publish a non-OK status (e.g. `CANVAS_STATUS_UUID_MISMATCH`) to the
    /// connected client so it can log an actionable error instead of hanging.
    pub fn publish_error(&self, status: u32, uuid: [u8; 16]) {
        let desc = CanvasDescriptor::error(status, uuid);
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some(ref client) = guard.client {
            if let Err(e) = send_descriptor(client.as_raw_fd(), &desc, None) {
                eprintln!("[dg-gpu] canvas ipc error send failed ({e}); dropping client");
                guard.client = None;
            }
        }
    }

    /// Returns a newly-requested GL device UUID from the plugin if it differs
    /// from the currently active bridge. Clears the dirty flag once read.
    pub fn take_requested_uuid(&self) -> Option<[u8; 16]> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        if !guard.uuid_dirty {
            return None;
        }
        guard.uuid_dirty = false;
        guard.requested_uuid
    }

    /// Last UUID reported by the plugin (if any), used when recreating the
    /// bridge on resize so we stay pinned to Unity's GL GPU.
    pub fn pinned_uuid(&self) -> Option<[u8; 16]> {
        self.inner.lock().ok().and_then(|g| g.requested_uuid)
    }
}

impl Drop for CanvasServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::fs::remove_file(&self.path);
    }
}

fn accept_loop(listener: UnixListener, inner: Arc<Mutex<ServerInner>>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

                let mut uuid = [0u8; 16];
                if let Err(e) = stream.read_exact(&mut uuid) {
                    eprintln!("[dg-gpu] canvas ipc handshake read failed: {e}");
                    continue;
                }
                let has_uuid = uuid.iter().any(|&b| b != 0);
                let wants_cpu = uuid == CPU_FALLBACK_UUID;

                if let Ok(mut guard) = inner.lock() {
                    let current_matches = match guard.current.as_ref() {
                        Some((desc, _)) => {
                            if desc.transport == CANVAS_TRANSPORT_CPU_SHM_FD {
                                // CPU SHM canvas works for every GL client regardless of GPU UUID.
                                true
                            } else if wants_cpu {
                                false
                            } else {
                                !has_uuid || desc.device_uuid == uuid
                            }
                        }
                        None => false,
                    };

                    if has_uuid {
                        guard.requested_uuid = Some(uuid);
                        if !current_matches {
                            guard.uuid_dirty = true;
                        }
                    }

                    if current_matches {
                        if let Some((desc, ref fd)) = guard.current {
                            if let Err(e) =
                                send_descriptor(stream.as_raw_fd(), &desc, Some(fd.as_raw_fd()))
                            {
                                eprintln!("[dg-gpu] canvas ipc initial send failed: {e}");
                                continue;
                            }
                        }
                    }
                    guard.client = Some(stream);
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                eprintln!("[dg-gpu] canvas ipc accept error: {e}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Client (plugin side)
// ---------------------------------------------------------------------------

pub struct ReceivedCanvas {
    pub desc: CanvasDescriptor,
    pub fd: OwnedFd,
}

struct ClientState {
    latest: Option<ReceivedCanvas>,
    last_error_status: u32,
}

/// Plugin-side background receiver for canvas FDs from the sidecar.
/// Never blocks Unity's render thread: `take_latest()` is a quick mutex swap.
pub struct CanvasClient {
    state: Arc<Mutex<ClientState>>,
    stop: Arc<AtomicBool>,
}

impl CanvasClient {
    pub fn start(path: PathBuf, gl_device_uuid: [u8; 16]) -> io::Result<Self> {
        let state = Arc::new(Mutex::new(ClientState {
            latest: None,
            last_error_status: CANVAS_STATUS_OK,
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("dg-canvas-client".into())
            .spawn(move || client_loop(path, gl_device_uuid, state_bg, stop_bg))?;

        Ok(Self { state, stop })
    }

    /// Take the most recently received canvas FD if one arrived since the last call.
    pub fn take_latest(&self) -> Option<ReceivedCanvas> {
        self.state.lock().ok()?.latest.take()
    }

    /// Non-zero if the sidecar reported an error (e.g. `CANVAS_STATUS_UUID_MISMATCH`).
    pub fn last_error_status(&self) -> u32 {
        self.state
            .lock()
            .map(|g| g.last_error_status)
            .unwrap_or(CANVAS_STATUS_OK)
    }
}

impl Drop for CanvasClient {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn client_loop(
    path: PathBuf,
    gl_device_uuid: [u8; 16],
    state: Arc<Mutex<ClientState>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let mut stream = match UnixStream::connect(&path) {
            Ok(s) => s,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };

        if stream.write_all(&gl_device_uuid).is_err() {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        // Short read timeout so `stop` is observed promptly on unload.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));

        while !stop.load(Ordering::Acquire) {
            match recv_descriptor(stream.as_raw_fd()) {
                Ok(Some((desc, fd_opt))) => {
                    if let Ok(mut guard) = state.lock() {
                        guard.last_error_status = desc.status;
                        if desc.status == CANVAS_STATUS_OK {
                            if let Some(fd) = fd_opt {
                                guard.latest = Some(ReceivedCanvas { desc, fd });
                            }
                        }
                    }
                }
                Ok(None) => {
                    // Sidecar closed socket (e.g. restarting) — loop to reconnect.
                    break;
                }
                Err(ref e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    #[test]
    fn socket_fd_roundtrip_and_uuid_handshake() {
        let sock_path = std::env::temp_dir().join(format!(
            "dg-test-ipc-{}.sock",
            std::process::id()
        ));
        let server = CanvasServer::bind(&sock_path).expect("bind");

        let uuid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let tmp = File::open("/dev/null").expect("open /dev/null");
        let desc = CanvasDescriptor::ok(42, 1920, 1080, 1920 * 1080 * 4, CANVAS_TILING_OPTIMAL, true, uuid);
        server.publish_canvas(desc, OwnedFd::from(tmp));

        let client = CanvasClient::start(sock_path.clone(), uuid).expect("client start");

        let mut got = None;
        for _ in 0..50 {
            if let Some(c) = client.take_latest() {
                got = Some(c);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let got = got.expect("received canvas");
        assert_eq!(got.desc, desc);
        assert!(unsafe { libc::fcntl(got.fd.as_raw_fd(), libc::F_GETFD) } != -1);

        // Now simulate a resize push.
        let tmp2 = File::open("/dev/null").expect("open /dev/null");
        let desc2 = CanvasDescriptor::ok(43, 1280, 720, 1280 * 720 * 4, CANVAS_TILING_OPTIMAL, true, uuid);
        server.publish_canvas(desc2, OwnedFd::from(tmp2));

        let mut got2 = None;
        for _ in 0..50 {
            if let Some(c) = client.take_latest() {
                got2 = Some(c);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let got2 = got2.expect("received resized canvas");
        assert_eq!(got2.desc.canvas_id, 43);
        assert_eq!(got2.desc.width, 1280);
    }
}
