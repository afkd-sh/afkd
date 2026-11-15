# Connecting your own AI

An AI client you already use — claude.ai, Claude Desktop, Claude Code, or any other client that
speaks the Model Context Protocol (MCP) — can read and change a configuration on
[app.afkd.sh](https://app.afkd.sh). It signs in to one configuration, reads its files, its
machines and its runs, and, when you allow it to write, writes the configuration's files, checks
them as `afkd validate`, `afkd lint` and `afkd fmt` do, saves them to the configuration's
machines, and starts, stops and restarts the configuration's services on them.

## The URL to add

Every configuration is reached through one URL:

```text
https://app.afkd.sh/mcp
```

A configuration's **Settings** page shows it in its *AI clients* card, with a button that copies
it. The client finds out which configuration it is for when it signs in: you pick one on the page
that asks, so the same URL serves every configuration you belong to.

## Adding it to a client

**claude.ai and Claude Desktop.** Open Settings, then Connectors, and add a custom connector with
the URL above. Claude opens app.afkd.sh in your browser to sign in.

**Claude Code.** Add it as an HTTP server, then run `/mcp` in a session to sign in:

```text
claude mcp add --transport http afkd https://app.afkd.sh/mcp
```

**Any other client.** Add the URL as a remote MCP server over Streamable HTTP. The server signs a
client in with OAuth: the client registers itself, and sends you to app.afkd.sh to approve it.

On that page you sign in to app.afkd.sh if you are not already, pick the configuration, and pick
what the client may do with it.

## Read and write

**Read** lets the client read the configuration and nothing more. It sees:

- its files, packages, services, queues and sandboxes, and how they are wired;
- its machines, and what their instances run;
- the steps of a run;
- its Graph.

**Read and write** adds the tools that change the configuration. Services, queues and sandboxes
are written in the configuration's text, as in any config, so there is no tool for each: the
client writes the files.

- **`write_file`** writes a file, and **`new_package`** makes a package: its first file, and the
  `import` line in `daemon.afk`. Each write lands in a **draft** that only this client sees, and
  answers what `validate` finds in the configuration it leaves, so the model fixes its own mistakes
  before it saves. Nothing reaches a machine.
- **`validate`**, **`lint`** and **`fmt`** check the draft as `afkd validate`, `afkd lint` and
  `afkd fmt` do. `fmt` writes its changes into the draft.
- **`save`** sends the draft to the configuration's machines, as a save in the editor does. It
  refuses a draft that does not load, so a configuration that does not load never reaches a
  machine. It also refuses to write over a file someone else saved after the client wrote it, and
  answers with that file's saved text, so the model writes it again on top of that text.
- **`layout`** keeps where the cards sit on the configuration's Graph.
- **`start_service`**, **`stop_service`** and **`restart_service`** start, stop and restart one of
  the configuration's services, named as the configuration declares it, such as `jobs.writer`.
  Every machine of the configuration is asked, and each does to the copies of the service it runs
  what `afkd start`, `afkd stop` and `afkd restart` do there, so a stop lets a run in flight
  finish first. The tool answers what each machine said: that it did it, or found it so already,
  or why not, or that it is offline, or that its afkd is older than these tools and was not
  asked, or that it did not answer in time. On a configuration of several machines, one that runs
  no copy of the service says so, which is no failure. A stopped service stays stopped through
  later saves, as after `afkd stop` on the machine, until it is started again.

The server tells the model the order to work in: read the language's manual first (afkd's
`llms.txt`, which the server offers as a resource), then write, validate and save.

The configuration's files then say who saved them as the client and the person who signed it in,
such as *Claude, signed in by Ada*, where a save in the editor names the person alone.

## Revoking a client

The *AI clients* card on the configuration's Settings page lists every client signed in to it:
its name, who signed it in, its access, and when it signed in and was last used. Who signed a
client in, and an organization's owner, can revoke it there. Its token is refused from then on,
and its draft goes with it. Deleting the configuration revokes every client signed in to it.
