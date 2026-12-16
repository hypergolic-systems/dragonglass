//! Double-buffered anonymous `memfd` RGBA8 canvas for Linux CPU fallback.
//!
//! Used automatically when zero-copy GPU sharing (`DMA-BUF -> Vulkan ->
//! GL_EXT_memory_object_fd`) is unavailable — for example under `Xvfb` or
//! `TrueVNC` (no DRI3, so CEF falls back to `on_paint`), on drivers lacking
//! `GL_EXT_memory_object_fd`, or when Unity's GLX device UUID does not match
//! any Vulkan device (e.g. legacy Nouveau GLX alongside NVK).
//!
//! Memory layout inside the `memfd`:
//!   - Bytes `0..64`: header
//!       * offset 0 (`AtomicU32`): `active_slot` (0 or 1)
//!       * offset 4 (`u32`): `width`
//!       * offset 8 (`u32`): `height`
//!       * offset 12 (`u32`): reserved (0)
//!   - Bytes `64 .. 64 + slot_bytes`: slot 0 (straight-alpha RGBA8, top-down)
//!   - Bytes `64 + slot_bytes .. 64 + 2 * slot_bytes`: slot 1
//!
//! Because the backing is an anonymous `memfd_create` passed via `SCM_RIGHTS`
//! over the existing session Unix socket, no files are created on `/dev/shm`
//! and the kernel reaps the memory automatically if either process crashes.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::linux_ipc::{dup_fd, CanvasDescriptor, CANVAS_TRANSPORT_CPU_SHM_FD};

pub const SHM_CANVAS_HEADER_SIZE: usize = 64;
const OFF_ACTIVE_SLOT: usize = 0;
const OFF_WIDTH: usize = 4;
const OFF_HEIGHT: usize = 8;

/// Writer side (owned by `dg-sidecar`).
pub struct ShmCanvasWriter {
    fd: OwnedFd,
    base: *mut u8,
    total_len: usize,
    canvas_id: u32,
    width: u32,
    height: u32,
    slot_bytes: usize,
}

unsafe impl Send for ShmCanvasWriter {}
unsafe impl Sync for ShmCanvasWriter {}

impl Drop for ShmCanvasWriter {
    fn drop(&mut self) {
        if !self.base.is_null() {
            unsafe {
                libc::munmap(self.base as *mut libc::c_void, self.total_len);
            }
        }
    }
}

impl ShmCanvasWriter {
    pub fn create(width: u32, height: u32) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err(format!("invalid shm canvas dimensions {width}x{height}"));
        }
        let slot_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "shm canvas size overflow".to_string())?;
        let total_len = SHM_CANVAS_HEADER_SIZE
            .checked_add(slot_bytes.checked_mul(2).ok_or("shm canvas double-buffer overflow")?)
            .ok_or("shm canvas total size overflow")?;

        let raw_fd = unsafe {
            libc::memfd_create(c"dragonglass-canvas".as_ptr(), libc::MFD_CLOEXEC)
        };
        if raw_fd < 0 {
            return Err(format!(
                "memfd_create failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        if unsafe { libc::ftruncate(fd.as_raw_fd(), total_len as libc::off_t) } != 0 {
            return Err(format!(
                "ftruncate({total_len}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!(
                "mmap({total_len}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let base = ptr as *mut u8;
        unsafe {
            ptr::write_bytes(base, 0, total_len);
            ptr::write(base.add(OFF_WIDTH) as *mut u32, width);
            ptr::write(base.add(OFF_HEIGHT) as *mut u32, height);
        }

        let canvas_id = next_shm_canvas_id();
        eprintln!(
            "[dg-gpu] cpu shm canvas ready: canvas_id=0x{canvas_id:08x} {width}x{height} \
             total={total_len} bytes (double-buffered memfd)"
        );

        Ok(Self {
            fd,
            base,
            total_len,
            canvas_id,
            width,
            height,
            slot_bytes,
        })
    }

    pub fn canvas_id(&self) -> u32 {
        self.canvas_id
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn descriptor(&self) -> CanvasDescriptor {
        CanvasDescriptor::cpu_shm(
            self.canvas_id,
            self.width,
            self.height,
            self.total_len as u64,
        )
    }

    pub fn export_fd(&self) -> Result<OwnedFd, String> {
        dup_fd(self.fd.as_raw_fd()).map_err(|e| format!("dup shm canvas fd failed: {e}"))
    }

    /// Write a straight-alpha RGBA8 frame via a closure that fills the back
    /// slot slice (`width * height * 4` bytes), then atomically flips
    /// `active_slot` with `Release` ordering so readers observe a tear-free frame.
    pub fn write_rgba_frame(&self, f: impl FnOnce(&mut [u8])) {
        let active = unsafe {
            AtomicU32::from_ptr(self.base.add(OFF_ACTIVE_SLOT) as *mut u32)
                .load(Ordering::Relaxed)
        };
        let back = if active == 0 { 1u32 } else { 0u32 };
        let offset = SHM_CANVAS_HEADER_SIZE + (back as usize) * self.slot_bytes;
        let dst = unsafe { std::slice::from_raw_parts_mut(self.base.add(offset), self.slot_bytes) };
        f(dst);
        unsafe {
            AtomicU32::from_ptr(self.base.add(OFF_ACTIVE_SLOT) as *mut u32)
                .store(back, Ordering::Release);
        }
    }

    /// Convert CEF's CPU `on_paint` premultiplied BGRA8 buffer (`width * height * 4`
    /// bytes, top-down) into straight-alpha RGBA8 in the back slot and flip.
    pub fn write_from_premul_bgra(&self, src_bgra: &[u8]) {
        let expected = self.slot_bytes;
        let copy_len = src_bgra.len().min(expected);
        self.write_rgba_frame(|dst| {
            bgra_premul_to_rgba_straight(&src_bgra[..copy_len], &mut dst[..copy_len]);
            if copy_len < expected {
                dst[copy_len..].fill(0);
            }
        });
    }
}

/// Reader side (owned by `dg-hud-plugin-linux`).
pub struct ShmCanvasReader {
    _fd: OwnedFd,
    base: *const u8,
    total_len: usize,
    canvas_id: u32,
    width: u32,
    height: u32,
    slot_bytes: usize,
}

unsafe impl Send for ShmCanvasReader {}
unsafe impl Sync for ShmCanvasReader {}

impl Drop for ShmCanvasReader {
    fn drop(&mut self) {
        if !self.base.is_null() {
            unsafe {
                libc::munmap(self.base as *mut libc::c_void, self.total_len);
            }
        }
    }
}

impl ShmCanvasReader {
    pub fn open(desc: &CanvasDescriptor, fd: OwnedFd) -> Result<Self, String> {
        if desc.transport != CANVAS_TRANSPORT_CPU_SHM_FD {
            return Err(format!("expected CPU SHM transport, got {}", desc.transport));
        }
        if desc.width == 0 || desc.height == 0 {
            return Err("invalid shm canvas dimensions".into());
        }
        let slot_bytes = (desc.width as usize)
            .checked_mul(desc.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or("shm canvas size overflow")?;
        let needed = SHM_CANVAS_HEADER_SIZE + slot_bytes * 2;
        let total_len = desc.alloc_size as usize;
        if total_len < needed {
            return Err(format!(
                "shm canvas too small: {total_len} < {needed}"
            ));
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                total_len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!(
                "mmap(shm canvas {total_len}) failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        Ok(Self {
            _fd: fd,
            base: ptr as *const u8,
            total_len,
            canvas_id: desc.canvas_id,
            width: desc.width,
            height: desc.height,
            slot_bytes,
        })
    }

    pub fn canvas_id(&self) -> u32 {
        self.canvas_id
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Borrow the currently active straight-alpha RGBA8 frame slice.
    pub fn active_rgba_slice(&self) -> &[u8] {
        let active = unsafe {
            AtomicU32::from_ptr(self.base.add(OFF_ACTIVE_SLOT) as *mut u32)
                .load(Ordering::Acquire)
        };
        let slot = if active == 0 { 0usize } else { 1usize };
        let offset = SHM_CANVAS_HEADER_SIZE + slot * self.slot_bytes;
        unsafe { std::slice::from_raw_parts(self.base.add(offset), self.slot_bytes) }
    }

    /// Sample one pixel at `(x, y)` (top-down) and return little-endian BGRA
    /// `u32` (`B | G<<8 | R<<16 | A<<24`) matching `DgHudNative_SamplePixel`.
    pub fn sample_bgra(&self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || (x as u32) >= self.width || (y as u32) >= self.height {
            return None;
        }
        let slice = self.active_rgba_slice();
        let off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let r = slice[off] as u32;
        let g = slice[off + 1] as u32;
        let b = slice[off + 2] as u32;
        let a = slice[off + 3] as u32;
        Some(b | (g << 8) | (r << 16) | (a << 24))
    }
}

/// Convert premultiplied BGRA8 pixels to straight-alpha RGBA8.
/// Fast-paths `a == 0` (transparent) and `a == 255` (opaque, pure swizzle),
/// which cover >95% of typical HUD pixels.
pub fn bgra_premul_to_rgba_straight(src_bgra: &[u8], dst_rgba: &mut [u8]) {
    debug_assert_eq!(src_bgra.len(), dst_rgba.len());
    let (src_px, _) = src_bgra.as_chunks::<4>();
    let (dst_px, _) = dst_rgba.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        let a = s[3];
        if a == 0 {
            d[0] = 0;
            d[1] = 0;
            d[2] = 0;
            d[3] = 0;
        } else if a == 255 {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        } else {
            let a32 = a as u32;
            let unpremul = |c: u8| -> u8 { (((c as u32) * 255 + (a32 / 2)) / a32).min(255) as u8 };
            d[0] = unpremul(s[2]);
            d[1] = unpremul(s[1]);
            d[2] = unpremul(s[0]);
            d[3] = a;
        }
    }
}

fn next_shm_canvas_id() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let pid = std::process::id();
    // Distinct mix constant from VulkanBridge so CPU and GPU canvas IDs never collide.
    let mixed = pid.wrapping_mul(0x7F4A_7C15) ^ seq.wrapping_mul(0xC2B2_AE35) ^ 0x5000_0000;
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_canvas_roundtrip_and_unpremul() {
        let writer = ShmCanvasWriter::create(4, 4).expect("create");
        let desc = writer.descriptor();
        let fd = writer.export_fd().expect("export_fd");
        let reader = ShmCanvasReader::open(&desc, fd).expect("open");

        let mut bgra = vec![0u8; 4 * 4 * 4];
        // (0,0): opaque encoding pixel R=0xDD, G=0x01, B=0x00, A=0xFF -> BGRA [00, 01, DD, FF]
        bgra[0..4].copy_from_slice(&[0x00, 0x01, 0xDD, 0xFF]);
        // (2,1): premul red rgba(255,0,0,0.5) -> BGRA [00, 00, 80, 80]
        let off = (4 + 2) * 4;
        bgra[off..off + 4].copy_from_slice(&[0x00, 0x00, 0x80, 0x80]);

        writer.write_from_premul_bgra(&bgra);

        let rgba = reader.active_rgba_slice();
        assert_eq!(&rgba[0..4], &[0xDD, 0x01, 0x00, 0xFF]);
        assert_eq!(&rgba[off..off + 4], &[0xFF, 0x00, 0x00, 0x80]);
        assert_eq!(reader.sample_bgra(2, 1), Some(0x80FF_0000));
        assert_eq!(reader.sample_bgra(3, 3), Some(0x0000_0000));
    }
}
