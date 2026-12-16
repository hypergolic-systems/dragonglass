#![allow(non_snake_case)]

//! Linux KSP native plugin (`libDgHudNative.so`). Counterpart of
//! `mod/native/darwin-universal/src/DgHudNative.mm` and
//! `crates/dg-hud-plugin-win/`.
//!
//! Only compiles real code on Linux; on macOS/Windows it is an empty cdylib
//! so workspace `cargo check` works uniformly across hosts.

#[cfg(target_os = "linux")]
mod gl;
#[cfg(target_os = "linux")]
mod imp;
#[cfg(target_os = "linux")]
mod sampler;
