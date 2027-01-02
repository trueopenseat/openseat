//! Ports that weigh a stream screen and a form screen. The dashboard gets its
//! own in FE-P4.

#[cfg(feature = "sample-form")]
pub mod form;
#[cfg(feature = "sample-log")]
pub mod log;
