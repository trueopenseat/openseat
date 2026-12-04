//! The Posit Connect extension of True Open Seat Hub.
//!
//! [`convert`] turns a bundle made by Connect's publishing clients into the
//! description of a Hub bundle. It is a pure function of the archive's
//! file list and the files it reads, and is always built: the Hub runs it
//! in a deployment's `convert` phase, and `openseat init` runs it on a
//! directory that holds a `manifest.json`.
//!
//! The routes Connect's clients call are built with the `server` feature.
//! They act only through the Hub's own API, as the caller.

pub mod convert;

pub use convert::ConnectConverter;
