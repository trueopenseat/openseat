//! How releases are compared (stage 5, C105).

/// The serial number of this release. It is raised by one in every
/// release that the two-release rule counts: a node does not join a
/// cluster while a member that is not ended is more than one serial away
/// from its own. The release list of the upgrade guide says which release
/// has which serial.
///
/// Every release before the first with several nodes counts as serial 1.
pub const SERIAL: u32 = 1;
