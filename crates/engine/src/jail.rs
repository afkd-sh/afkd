//! The jail channel, from both ends. A closed set of messages ([`wire`]) a jail and the daemon
//! exchange over a [`JailLink`](link::JailLink) that moves encoded frames, and the file
//! descriptors that ride with them ([`link`]). The daemon's end is the
//! [`JailServer`](server::JailServer), which serves the jail by applying each message to the
//! real handles of the scope it runs for ([`server`]). The jail's end is the
//! [`JailClient`](client::JailClient), which multiplexes the jail's requests over the link and
//! mirrors the daemon's stop ([`client`]), and the proxies the jail's context is made of, each
//! standing in for a handle of the daemon ([`proxy`]). The seam through which a jail asks for
//! cgroup leaves, and a daemon grants them, is [`leaf`].

pub(crate) mod client;
pub mod leaf;
pub mod link;
pub(crate) mod proxy;
pub(crate) mod server;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod wire;
