//! Silica: the standard library's sockets, and one wait for all of them.

mod selector;
pub(crate) use self::selector::{event, Event, Events, Selector, Waker};

cfg_net! {
    mod source;
    pub(crate) use self::source::IoSourceState;

    mod net;
    pub(crate) mod tcp;
    pub(crate) mod udp;
}
