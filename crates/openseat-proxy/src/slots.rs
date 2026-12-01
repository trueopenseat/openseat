//! Where the proxy gets a slot on an instance, and a connection to it.
//!
//! The proxy may not depend on the execution backend, and a dispatcher
//! cannot be built without one. So the proxy talks to two small
//! interfaces: [`Slots`], which [`DispatcherSlots`] implements over the
//! real [`Dispatcher`], and [`Connector`], which the hub implements with
//! the backend's `connect`.

use openseat_dispatch::{Acquired, Dispatcher, Lease, Refusal, Request, Wait};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::ports::PortFuture;
use std::io;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};

/// A byte stream to an instance's listener.
pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

pub type BoxIo = Box<dyn Io>;

/// Opens connections to instances. The hub implements it in one line:
/// `backend.connect(lease.instance())`, boxed.
pub trait Connector: Send + Sync {
    /// A new connection to the listener of the lease's instance.
    fn connect<'a>(&'a self, lease: &'a Lease) -> PortFuture<'a, io::Result<BoxIo>>;
}

/// The right to send one request, or keep one WebSocket, on an instance.
/// Dropping it gives the slot back.
pub trait Slot: Send + Sync {
    fn instance_id(&self) -> &InstanceId;

    /// The routing value to set as the routing cookie; `Some` only when
    /// this request began a session.
    fn routing_value(&self) -> Option<&str>;

    /// Reports traffic on a slot that stays open, such as a WebSocket.
    fn activity(&self);

    /// A new connection to the instance.
    fn connect(&self) -> PortFuture<'_, io::Result<BoxIo>>;
}

/// The answer to [`Slots::acquire`].
pub enum Grant {
    Granted(Box<dyn Slot>),
    /// Only for page requests: serve the starting page.
    Wait(Wait),
    /// No slot, and none to wait for.
    Refused(Refusal),
}

/// Hands out slots on the instances of spaces.
pub trait Slots: Send + Sync {
    fn acquire(&self, space: SpaceId, request: Request) -> PortFuture<'_, Grant>;
}

/// [`Slots`] over the dispatcher.
pub struct DispatcherSlots {
    dispatcher: Arc<Dispatcher>,
    connector: Arc<dyn Connector>,
}

impl DispatcherSlots {
    pub fn new(dispatcher: Arc<Dispatcher>, connector: Arc<dyn Connector>) -> Self {
        Self {
            dispatcher,
            connector,
        }
    }
}

struct Leased {
    // Dropping the lease releases the slot.
    lease: Lease,
    dispatcher: Arc<Dispatcher>,
    connector: Arc<dyn Connector>,
}

impl Slot for Leased {
    fn instance_id(&self) -> &InstanceId {
        self.lease.instance_id()
    }

    fn routing_value(&self) -> Option<&str> {
        self.lease.routing_value()
    }

    fn activity(&self) {
        self.dispatcher.activity(&self.lease);
    }

    fn connect(&self) -> PortFuture<'_, io::Result<BoxIo>> {
        self.connector.connect(&self.lease)
    }
}

impl Slots for DispatcherSlots {
    fn acquire(&self, space: SpaceId, request: Request) -> PortFuture<'_, Grant> {
        Box::pin(async move {
            match self.dispatcher.acquire(space, request).await {
                Acquired::Granted(lease) => Grant::Granted(Box::new(Leased {
                    lease,
                    dispatcher: Arc::clone(&self.dispatcher),
                    connector: Arc::clone(&self.connector),
                })),
                Acquired::Wait(wait) => Grant::Wait(wait),
                Acquired::AtCapacity(refusal) => Grant::Refused(refusal),
            }
        })
    }
}
