//! `afkd-claude`'s integration tests as one test program: each file beside this one is a module
//! of it, so the crate's dependencies link once.

mod claude_worker_pipes;
mod claude_worker_session;
mod live_streamed_launch;
