# nobilis

A chat daemon. It speaks IRC, Discord, Matrix, Kick and Sneedchat (SneedChat, the chat built
into Kiwi Farms), and translates all of them into one unified JSON model — accounts, buffers, messages
— served over a Unix socket.

Frontends talk to that model and never to a protocol. Two exist today: [moho](https://github.com/Moho-Chat/moho),
an Electron desktop client, and dms-chat, a Quickshell/QML shell plugin.

## Building

```bash
cargo build --release
```

## Wire protocol

Newline-delimited JSON over a Unix socket at `$XDG_RUNTIME_DIR/nobilis/nobilis.sock`, or on Windows over a named pipe
that is found and checked as the top of `src/ipc.rs` says:

```
request:  {"id": 1, "method": "sendMessage", "params": {...}}
response: {"id": 1, "result": {...}}  or  {"id": 1, "error": "..."}
push:     {"event": "message", "data": {...}}
```

The calls and events are whatever `src/rpc/methods.rs` matches on and the runtime emits - that
is the one list that cannot go stale, and moho's
[ARCHITECTURE.md](https://github.com/Moho-Chat/moho/blob/master/ARCHITECTURE.md) describes the
shape of it and what each backend implements. The ones every service shares are `listAccounts`,
`listBuffers`, `sendMessage`, `editMessage`, `deleteMessage`, `toggleReaction`, `subscribe` and
`getBacklog`; everything a service has that the others do not is a call of its own.

`message`, `presenceChange`, `messageUpdated`, `messageDeleted` and `reactionsChanged` are only
delivered to clients that called `subscribe` for that buffer; everything else broadcasts.

## Licence

GPL-3.0-or-later. See [LICENSE](LICENSE).

The XMPP backend uses the xmpp-rs crates (`tokio-xmpp`, `xmpp-parsers`, `jid`, `minidom`, `sasl`, `xso`), which are MPL-2.0: their own files stay
under that licence, and the daemon as a whole is distributed under the GPL as above, which MPL-2.0 section 3.3 allows. Nothing of
theirs is modified. The OMEMO (Signal protocol) code in `src/backend/xmpp/omemo/` is written here from the specifications.

The Signal backend uses Signal's `libsignal` and the Whisperfish crates built on it (`libsignal-service-rs`, `presage`), which are licensed **AGPL-3.0**. GPL-3.0 section 13 allows the two to be combined, and the combination as a whole is then offered under the terms of the AGPL as well: anyone who uses this daemon over a network must be able to get its source, which is this repository. Signal's fork of `curve25519-dalek` (BSD-3-Clause) replaces the upstream crate everywhere in the build, and Discord's DAVE crate `davey` is vendored in `vendor/davey` moved onto a newer openmls (see `vendor/davey/PATCHED.md` for why).
