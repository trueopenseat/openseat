//! The pieces of the container backend that speak to the runtime (C72,
//! C93): [`api`], the client of the runtime's HTTP API over its Unix
//! socket; [`spec`], the body of the one call that makes a container; and
//! [`drift`], what the runtime made compared with the plan (C113(3));
//! [`maint`], maintenance containers; [`transfer`], the operation
//! directories through which trees cross (C90); and [`trees`], the kind's
//! trees checked, made and removed (C89, C104). Nothing here starts,
//! stops or tracks an instance by itself.

pub mod api;
pub mod drift;
pub mod maint;
pub mod spec;
pub mod transfer;
pub mod trees;
