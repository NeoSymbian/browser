// SPDX-License-Identifier: Apache-2.0
//! The phone's CPU calls Files' player uses (FA12): each media thread pins itself to a core, and the media boost keeps
//! the clocks up while something plays. No-ops off NeoSymbian.

/// The Pixel's cores: 0-5 are A55s, 6-7 the A75s. Video decode and conversion get a big core.
pub const VIDEO_CPU: usize = 7;
pub const AUDIO_CPU: usize = 5;
pub const DEMUX_CPU: usize = 4;
/// WB7c's direct path: the converter (the other A75), so a picture converts while the next one decodes.
pub const CONVERT_CPU: usize = 6;
/// WB9d: the converter's helper, which draws the bottom rows of each picture. An A55 nobody else pins: 0 takes every
/// interrupt (the kernel routes all SPIs to CPU 0), 4 and 5 run the demuxer and the audio thread, which must not underrun.
pub const HELPER_CPU: usize = 3;
/// The boost asked for each time, renewed every second while playing.
pub const BOOST_MS: usize = 2000;

/// `EKernelHalLockThreadToCpu` (kernel HAL group 0, function 19) for the calling thread.
pub fn pin(cpu: usize) {
    #[cfg(target_os = "symbian")]
    // SAFETY: the kernel takes the CPU as a plain value in a1; a CPU it doesn't run is refused (KErrArgument).
    unsafe {
        e32::sys::ui::hal_function(0, 19, cpu as *mut u8, core::ptr::null_mut());
    }
    #[cfg(not(target_os = "symbian"))]
    let _ = cpu;
}

/// `ENeoHalCpuBoost` (variant HAL group 1, 0x4e29): top clocks for `ms`.
pub fn boost(ms: usize) {
    #[cfg(target_os = "symbian")]
    // SAFETY: the kernel takes the milliseconds as a plain value in a1; without the call it fails harmlessly.
    unsafe {
        e32::sys::ui::hal_function(1, 0x4e29, ms as *mut u8, core::ptr::null_mut());
    }
    #[cfg(not(target_os = "symbian"))]
    let _ = ms;
}
