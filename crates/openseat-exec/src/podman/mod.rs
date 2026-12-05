//! The pieces of the container backend that speak to the runtime (C72,
//! C93): [`api`], the client of the runtime's HTTP API over its Unix
//! socket, and [`spec`], the body of the one call that makes a container.
//! Nothing here starts, stops or tracks an instance by itself.

pub mod api;
pub mod spec;
