//! Mail (stage 3a): the text of a mail about a run, and sending one mail
//! at a time to the operator's SMTP server.
//!
//! The Hub's outbox decides what to send and to whom; this crate only
//! writes the text and talks to the server. It depends on
//! `openseat-types` alone.

mod compose;
mod smtp;

pub use compose::{compose, compose_follow_failed, compose_test};
pub use smtp::{Smtp, TIMEOUT};
