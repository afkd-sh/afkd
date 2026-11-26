//! The daemon side of a jail channel: a closed set of messages ([`wire`]) a jail and the daemon
//! exchange over a [`JailLink`](link::JailLink) that moves encoded frames ([`link`]), and the
//! [`JailServer`](server::JailServer) that serves the jail's end by applying each message to the
//! real handles of the scope it runs for ([`server`]).

pub(crate) mod link;
pub(crate) mod server;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod wire;
