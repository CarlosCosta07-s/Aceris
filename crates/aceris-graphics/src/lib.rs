//! Native GPU presentation backends shared by the Aceris frontends.

mod pica_vertex_compute;

pub use pica_vertex_compute::{
    PICA_VERTEX_COMPUTE_WORKGROUP_SIZE, PicaVertexComputeError,
    PicaVertexComputePipeline, PicaVertexComputeReadback, PicaVertexComputeVertex,
    build_pica_vertex_compute_wgsl,
};
//!
//! This crate deliberately stays outside aceris-core: operating-system
//! windows, GPU instances, surfaces, swapchains and host API objects are not
//! guest PICA state. The first GPU path uploads completed LCD frames to a host
//! texture and presents them through Direct3D 12, Vulkan, or OpenGL/OpenGL ES. Android RGBA
//! frames and desktop BGRX frames are uploaded in their native byte order; the
//! BGRX path avoids a per-frame CPU channel-conversion pass. The software PICA
//! renderer remains the compatibility reference and fallback.
//!
//! The raw-surface constructor is unsafe because the caller owns the native
//! display/window lifetime. The presenter must be dropped before those native
//! objects are destroyed.
mod pica_vertex_compute;

pub use pica_vertex_compute::{
    PICA_VERTEX_COMPUTE_WORKGROUP_SIZE, PicaVertexComputeError, PicaVertexComputePipeline,
    PicaVertexComputeReadback, PicaVertexComputeVertex, build_pica_vertex_compute_wgsl,
};

