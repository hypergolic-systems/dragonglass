#[cfg(target_os = "macos")]
pub mod iosurface_bridge;

#[cfg(target_os = "macos")]
pub use iosurface_bridge::IOSurfaceBridge;

#[cfg(target_os = "windows")]
pub mod d3d11_bridge;
#[cfg(target_os = "windows")]
mod unpremul_pass;

#[cfg(target_os = "windows")]
pub use d3d11_bridge::{canvas_handle_name, D3D11Bridge};

#[cfg(target_os = "linux")]
pub mod linux_ipc;
#[cfg(target_os = "linux")]
pub mod shm_canvas;
#[cfg(target_os = "linux")]
pub mod vulkan_bridge;
#[cfg(target_os = "linux")]
mod vulkan_unpremul_spv;

#[cfg(target_os = "linux")]
pub use linux_ipc::{
    canvas_socket_path, dup_fd, CanvasClient, CanvasDescriptor, CanvasServer, ReceivedCanvas,
    CANVAS_STATUS_ERROR, CANVAS_STATUS_OK, CANVAS_STATUS_UUID_MISMATCH, CANVAS_TILING_LINEAR,
    CANVAS_TILING_OPTIMAL, CANVAS_TRANSPORT_CPU_SHM_FD, CANVAS_TRANSPORT_GPU_OPAQUE_FD,
    CPU_FALLBACK_UUID,
};
#[cfg(target_os = "linux")]
pub use shm_canvas::{bgra_premul_to_rgba_straight, ShmCanvasReader, ShmCanvasWriter};
#[cfg(target_os = "linux")]
pub use vulkan_bridge::{format_uuid, DmaBufFrame, DmaBufPlane, VulkanBridge, VulkanBridgeError};
