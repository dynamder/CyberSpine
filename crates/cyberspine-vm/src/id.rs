//! Monotonic id sources, one per kind of handle.

use core::marker::PhantomData;

use cyberspine_arbiter::TicketId;
use cyberspine_core::exec::InstanceId;

/// Issues one id per call and never reuses one.
///
/// The counter is private so a caller cannot mint an id that was never issued;
/// the only way to get one is [`IdSource::issue`].
pub(crate) struct IdSource<T> {
    next: u64,
    _kind: PhantomData<fn() -> T>,
}

impl<T> IdSource<T> {
    pub(crate) const fn new() -> Self {
        Self {
            next: 0,
            _kind: PhantomData,
        }
    }
}

impl IdSource<InstanceId> {
    pub(crate) fn issue(&mut self) -> InstanceId {
        let id = InstanceId::new(self.next);
        self.next += 1;
        id
    }
}

impl IdSource<TicketId> {
    pub(crate) fn issue(&mut self) -> TicketId {
        let id = TicketId::new(self.next);
        self.next += 1;
        id
    }
}
