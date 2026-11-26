//! The tool-server seam (reference §7.6): where a send that hands its agent procs as tools
//! opens the server the agent's CLI reaches them by. The engine speaks the protocol over
//! the lines a connection carries ([`crate::mcp`]); binding a socket, and the bridge the
//! CLI starts, are the effectful crate's.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How an agent's CLI reaches the server of one send's tools: the stdio MCP server it
/// starts, and what a confined agent must be able to reach for that server to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMount {
    /// The program the CLI starts as its MCP server, named [`crate::mcp::SERVER`].
    pub command: PathBuf,
    /// The program's arguments.
    pub args: Vec<String>,
    /// The directory holding what the program connects to, which a confining backend binds
    /// read-write.
    pub dir: PathBuf,
    /// The files the program needs that a confining backend binds read-only, such as the
    /// program itself.
    pub read_only: Vec<PathBuf>,
}

/// One connection to a tool server.
pub struct ToolConnection {
    /// The lines the agent's CLI sends.
    pub lines: Box<dyn BufRead + Send>,
    /// Where the answers go.
    pub answers: Box<dyn Write + Send>,
    /// Ends the connection, so a read blocked on `lines` returns: the server calls it when
    /// the agent's call ends.
    pub close: Box<dyn FnOnce() + Send>,
}

impl std::fmt::Debug for ToolConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolConnection").finish_non_exhaustive()
    }
}

/// What opens a tool server for one send (reference §7.6): the process that runs the agent,
/// script or daemon, serves its tools.
pub trait ToolHost {
    /// Opens a server of its own for one send, reachable only through its mount.
    ///
    /// # Errors
    ///
    /// Why no server could be opened, for the send's error.
    fn open(&self) -> Result<Box<dyn ToolListener>, String>;

    /// Whether this host has a server open whose mount directory is `dir`: how the daemon
    /// tells a directory a jailed body names for its worker as the one of a tool server it
    /// opened itself, from any other. Only a server this host opened and has not closed
    /// holds; the default holds none.
    fn holds(&self, dir: &Path) -> bool {
        let _ = dir;
        false
    }
}

/// A tool server opened for one send, which closes when it is dropped.
pub trait ToolListener: Send + Sync {
    /// How the agent's CLI reaches this server.
    fn mount(&self) -> ToolMount;

    /// The next connection, or `None` when none arrived within about `wait`.
    ///
    /// # Errors
    ///
    /// An I/O error that ends the server.
    fn accept(&self, wait: Duration) -> io::Result<Option<ToolConnection>>;
}

/// The tool host of a process that serves no tools: every open fails, so a send with tools
/// answers why without running its agent.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoToolHost;

impl ToolHost for NoToolHost {
    fn open(&self) -> Result<Box<dyn ToolListener>, String> {
        Err("this process serves no tools".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mount with unicode paths and arguments comes back equal from its JSON.
    #[test]
    fn a_tool_mount_round_trips_through_serde_json() {
        let mount = ToolMount {
            command: PathBuf::from("/usr/local/bin/afkd-brücke"),
            args: vec!["--sock".to_owned(), "/tmp/sôcket/日本".to_owned()],
            dir: PathBuf::from("/tmp/sôcket"),
            read_only: vec![PathBuf::from("/usr/lib/libé.so")],
        };
        let text = serde_json::to_string(&mount).unwrap();
        assert_eq!(serde_json::from_str::<ToolMount>(&text).unwrap(), mount);
    }
}
