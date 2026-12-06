// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![doc = include_str!("../README.md")]

// LOCAL PATCH: vendored copy, keep upstream warnings out of our build.
#![allow(warnings)]

mod plugin;
pub mod proto;
mod room;
pub mod rtc_engine;

pub mod webrtc {
    pub use libwebrtc::*;

    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::rtc_engine::lk_runtime::WebRtcRuntimeInitializedError;

    /// Enables zero playout delay for native video receivers created by the shared WebRTC runtime.
    ///
    /// Call this before creating local tracks or connecting a room. Repeated calls are allowed,
    /// but enabling the mode after the default WebRTC runtime is active returns
    /// [`WebRtcRuntimeInitializedError`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn enable_zero_playout_delay() -> Result<(), WebRtcRuntimeInitializedError> {
        crate::rtc_engine::lk_runtime::LkRuntime::enable_zero_playout_delay()
    }
}

pub use room::*;

/// LOCAL PATCH (matrixmusicstreamer): high-quality stereo Opus publishing.
///
/// Upstream's Rust SDK never requests stereo outside single-PC mode, so
/// libwebrtc encodes mono Opus in VoIP (speech) mode at ~32 kbps, whatever
/// `AudioEncoding::max_bitrate` says. Setting a non-zero bitrate here makes
/// published audio tracks advertise `TfStereo` to the SFU and adds
/// `stereo=1;sprop-stereo=1;maxaveragebitrate=N` to the Opus fmtp of the
/// SFU's answer, which is what livekit-client (JS) does.
pub mod music_patch {
    use std::sync::atomic::{AtomicU32, Ordering};

    static OPUS_STEREO_BITRATE: AtomicU32 = AtomicU32::new(0);

    /// 0 disables the patch (upstream behaviour). Call before publishing.
    pub fn set_opus_stereo_bitrate(bps: u32) {
        OPUS_STEREO_BITRATE.store(bps, Ordering::Relaxed);
    }

    pub fn opus_stereo_bitrate() -> Option<u32> {
        match OPUS_STEREO_BITRATE.load(Ordering::Relaxed) {
            0 => None,
            b => Some(b),
        }
    }
}

/// `use livekit::prelude::*;` to import livekit types
pub mod prelude;

// Platform Audio Device Module (ADM) management
#[cfg(not(target_arch = "wasm32"))]
mod platform_audio;
#[cfg(not(target_arch = "wasm32"))]
pub use platform_audio::*;

pub use plugin::*;

mod utils;
