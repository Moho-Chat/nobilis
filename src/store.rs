use crate::model::{Attachment, Embed, Message, Reaction, ReplyPreview};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

/// Scrollback store - same schema/path convention as daemon/nobilis/store.c's
/// messages table, so an existing scrollback.db opens with zero migration.
pub struct Store {
    /// Something that was plain text in the write-ahead log has been sealed since, so the log is to be emptied.
    log_holds_plaintext: std::sync::atomic::AtomicBool,
    conn: Mutex<Connection>,
}

/// A transfer as it is kept on disk.
///
/// Deliberately not `runtime::DccTransfer`: that one carries a cancel flag and
/// the offer it came from, which are about a transfer that is happening rather
/// than one that happened, and have no meaning once it is written down.
#[derive(Clone, Debug)]
pub struct TransferRow {
    pub id: String,
    pub account_id: String,
    pub outgoing: bool,
    pub peer: String,
    pub file_name: String,
    pub raw_name: String,
    pub size: u64,
    pub received: u64,
    pub state: String,
    pub path: Option<String>,
    pub error: Option<String>,
    pub ts: i64,
    /// "dcc" or "export". Added after the table existed, so every row written
    /// before it defaults to the only thing it could have been.
    pub kind: String,
}

impl Store {
    pub fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open(db_path)
            .with_context(|| format!("opening scrollback db at {}", db_path.display()))?;


        // Only takes effect for a brand-new file (or after a full VACUUM,
        // which isn't done automatically here since that could be slow on
        // an existing multi-month scrollback.db) - lets incremental_vacuum
        // actually hand freed pages back to the OS after prune_old_messages/
        // delete_message, instead of SQLite just quietly reusing them
        // in-place forever without the file ever shrinking on disk.
        let _ = conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;");
        // Strictly after auto_vacuum, and that is not a style choice: SQLite
        // will not change auto_vacuum on a database that is already in WAL
        // mode, and says nothing when it refuses. Setting WAL first left every
        // newly created scrollback.db at auto_vacuum=NONE, which makes the
        // incremental_vacuum below a permanent no-op - the file would free
        // pages internally and never hand one back. Found by a vacuum that
        // reclaimed nothing while reporting that it had.
        // Write-ahead logging, and don't fsync on every one.
        //
        // Every message written here is its own implicit transaction - there
        // is no BEGIN anywhere in this file - so in the default rollback
        // journal at synchronous=FULL each arriving line costs a journal write
        // and an fsync. Measured on an ext4 SSD, replaying this file's own
        // one-insert-per-statement pattern: 26.19ms per insert as it was,
        // 13.31ms in WAL alone, 0.01ms in WAL at NORMAL.
        //
        // It compounds because the connection below is behind a single mutex:
        // those 26ms block every read as well, including backlog fetches and
        // the LIKE scan that serves search. A 500-message backfill was thirteen
        // seconds of held lock, and a channel at 20 lines a second needed 520ms
        // of fsync for every second of traffic, which is not a thing it can
        // keep up with. WAL also stops writers blocking readers, which is the
        // other half of that.
        //
        // What NORMAL gives up is the last transaction if the machine loses
        // power - never a corrupt database. For scrollback that is a line or
        // two of chat, against a daemon that could not keep up with a busy
        // channel.
        //
        // journal_mode returns the mode it settled on rather than nothing, so
        // it is asked rather than told: WAL needs shared memory and a
        // filesystem that supports it, and a database on NFS or similar will
        // quietly stay in rollback mode. Worth a line in the log rather than a
        // silent assumption, since it is the difference above.
        match conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0)) {
            Ok(mode) if mode.eq_ignore_ascii_case("wal") => {}
            Ok(mode) => tracing::warn!(
                "scrollback db stayed in {mode} journal mode - every message will fsync"
            ),
            Err(e) => tracing::warn!("could not put the scrollback db into WAL mode: {e}"),
        }
        // Persistent in the database file for journal_mode, per-connection for
        // synchronous, which is why this one is set every time.
        let _ = conn.execute_batch("PRAGMA synchronous = NORMAL;");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                msg_id TEXT,
                buffer_id TEXT NOT NULL,
                from_nick TEXT,
                body TEXT,
                ts INTEGER NOT NULL,
                is_action INTEGER NOT NULL DEFAULT 0,
                is_highlight INTEGER NOT NULL DEFAULT 0,
                kind TEXT NOT NULL DEFAULT 'chat'
            );
            CREATE INDEX IF NOT EXISTS idx_messages_buffer_ts ON messages(buffer_id, ts);
            CREATE TABLE IF NOT EXISTS transfers (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                outgoing INTEGER NOT NULL DEFAULT 0,
                peer TEXT NOT NULL,
                file_name TEXT NOT NULL,
                raw_name TEXT NOT NULL,
                size INTEGER NOT NULL DEFAULT 0,
                received INTEGER NOT NULL DEFAULT 0,
                state TEXT NOT NULL,
                path TEXT,
                error TEXT,
                ts INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_transfers_ts ON transfers(ts);
            /* Polls and predictions, kept so they can be read back after the
               fact. The card on screen is a live thing, but what was voted
               on last night outlives the minute the vote was open - and
               outlives this process, which is why it is kept here rather
               than in the runtime memory.

               One row per card, replaced as the votes come in: card_id is
               whatever the service uses to mean the same poll, or the moment
               it started where the service names nothing. */
            /* What a message said before each edit, oldest first: its earlier versions, for showing an edit's history. */
            CREATE TABLE IF NOT EXISTS message_edits (
                buffer_id TEXT NOT NULL,
                msg_id TEXT NOT NULL,
                body TEXT NOT NULL,
                replaced_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_message_edits ON message_edits(buffer_id, msg_id);
            CREATE TABLE IF NOT EXISTS live_cards (
                buffer_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                card_id TEXT NOT NULL,
                title TEXT NOT NULL,
                body TEXT NOT NULL,
                ts INTEGER NOT NULL,
                PRIMARY KEY (buffer_id, kind, card_id)
            );
            CREATE INDEX IF NOT EXISTS idx_live_cards_ts ON live_cards(buffer_id, ts);",
        )?;
        // Defensive no-ops for a scrollback.db predating these columns,
        // same as store.c's post-hoc ALTER TABLE. Ignore "duplicate column".
        for stmt in [
            "ALTER TABLE transfers ADD COLUMN kind TEXT NOT NULL DEFAULT 'dcc'",
            "ALTER TABLE messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'chat'",
            "ALTER TABLE messages ADD COLUMN reply_to_id TEXT",
            "ALTER TABLE messages ADD COLUMN reply_to_from TEXT",
            "ALTER TABLE messages ADD COLUMN reply_to_body TEXT",
            "ALTER TABLE messages ADD COLUMN edited INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE messages ADD COLUMN reactions TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE messages ADD COLUMN is_own INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE messages ADD COLUMN avatar_url TEXT",
            "ALTER TABLE messages ADD COLUMN embeds TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE messages ADD COLUMN attachments TEXT NOT NULL DEFAULT '[]'",
            // How the sender looked, where the service says: their colour and
            // what they have earned. Persisted rather than live-only, or
            // reopening a conversation would strip a chat of the thing that
            // makes it readable.
            "ALTER TABLE messages ADD COLUMN sender_color TEXT",
            "ALTER TABLE messages ADD COLUMN badges TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE messages ADD COLUMN sender_id TEXT",
            // Matrix sends a formatted body alongside the plain one. Kept
            // separate rather than replacing body: the plain text is the
            // fallback every other protocol uses and the one search reads.
            "ALTER TABLE messages ADD COLUMN html TEXT",
            // Buttons and menus on a message. Kept rather than shown live and
            // forgotten: a role picker or a ticket panel is posted once and
            // pressed for months, so a client that lost them on restart would
            // be showing a message whose whole point had gone.
            "ALTER TABLE messages ADD COLUMN components TEXT NOT NULL DEFAULT '[]'",
            // How far one of the account's own messages has got (sent, delivered, read), where the service says.
            "ALTER TABLE messages ADD COLUMN delivery TEXT",
            // Which kind of conversation this was said in.
            //
            // Buffers live only as long as the daemon does - they are rebuilt
            // as connections come back and rejoin - so a query that scoped
            // itself to the ones currently known could not see anything said
            // in a channel not yet rejoined. That is why mentions appeared to
            // vanish over a restart: the messages were here all along, and
            // nothing could name the conversations they belonged to.
            "ALTER TABLE messages ADD COLUMN buffer_kind TEXT",
            // Whether reply_to_id names a thread rather than a single message.
            // Same column pair for both because the protocol says both the
            // same way; what differs is that a thread can be opened and
            // continued, and a reply target cannot.
            "ALTER TABLE messages ADD COLUMN reply_is_thread INTEGER NOT NULL DEFAULT 0",
            // Whether that reference is a message brought here rather than
            // one answered - see model::ReplyPreview::forwarded.
            "ALTER TABLE messages ADD COLUMN reply_forwarded INTEGER NOT NULL DEFAULT 0",
            // The message a chain of replies grew from - see
            // model::ReplyPreview::thread_root.
            "ALTER TABLE messages ADD COLUMN reply_thread_root TEXT",
            // A message the service took down and this client kept - see
            // model::Moderated. JSON, and null for a message nobody removed.
            "ALTER TABLE messages ADD COLUMN moderated TEXT",
            // The conversation a reply's target is in, when it is another - see model::ReplyPreview::chat.
            "ALTER TABLE messages ADD COLUMN reply_chat TEXT",
        ] {
            let _ = conn.execute(stmt, []);
        }

        // Every arrival and departure that happened to contain your name was
        // recorded as a mention of you - see model::is_room_event for how, and
        // for the shutdown that made it obvious. New ones no longer are; these
        // are the ones already written down, and they are the difference
        // between a mentions inbox and a list of everyone who has ever walked
        // past you. Measured on the store that reported this: 486 of them
        // against 48 real mentions.
        let _ = conn.execute(
            "UPDATE messages SET is_highlight = 0 WHERE is_highlight = 1 AND kind IN \
             ('join','part','quit','nick','mode','topic','system','matrixJoin','matrixInvite','matrixKick','matrixQuit')",
            [],
        );

        // Sneedchat's account ids used to be spelled "sockchat:", after the
        // implementation this backend was written by studying rather than
        // after the chat itself. Buffer ids are built from the account id, so
        // every message ever stored for it carries the old spelling - and
        // without this they would all belong to conversations that no longer
        // exist under any name.
        let _ = conn.execute(
            "UPDATE messages SET buffer_id = 'sneedchat:' || substr(buffer_id, 10) WHERE buffer_id LIKE 'sockchat:%'",
            [],
        );

        // A message id identifies a message, so recording one twice is always
        // a mistake - but nothing said so, and a backend that replays history
        // on reconnect quietly stacked up copies. Sneedchat did: seven
        // identical rows for the same id, one per reconnect.
        //
        // That was not merely wasted space. A frontend keys its rendered rows
        // by message id, and duplicate keys leave a list that cannot be
        // reconciled - rows from the last conversation survive being switched
        // away from and sit above the new one's, which reads as one channel's
        // history bleeding into another's.
        //
        // Deduplicated before the index is added, since it cannot be created
        // while the rows it forbids are still there. The copies are identical
        // and the oldest row of each set is kept, so nothing is lost. NULL
        // msg_ids are left alone: SQLite treats them as distinct, which is
        // right - a row with no id makes no claim about being the same
        // message as any other.
        let _ = conn.execute(
            "DELETE FROM messages WHERE id NOT IN (
                 SELECT MIN(id) FROM messages WHERE msg_id IS NOT NULL GROUP BY buffer_id, msg_id
             ) AND msg_id IS NOT NULL",
            [],
        );
        let _ = conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_unique ON messages(buffer_id, msg_id)",
            [],
        );
        // Which Matrix reaction events have been counted, so counting one
        // twice is impossible rather than merely unlikely.
        //
        // A reaction used to be a number that incoming events nudged up and
        // down. That is only correct if every event arrives exactly once, and
        // Matrix makes no such promise: an initial sync replays the recent
        // timeline, so every reconnect re-delivered the same reactions and
        // added them again. Against a homeserver that was flapping, one
        // message in a busy room reached a count of 33,224.
        //
        // Keyed by the reaction's own event id, the arithmetic disappears: the
        // count is how many distinct reaction events are on record, and seeing
        // one twice changes nothing. It is on disk rather than in memory for
        // the same reason - the duplicates arrive *across* restarts, which is
        // exactly when an in-memory guard is empty.
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS matrix_reactions (
                 event_id TEXT PRIMARY KEY,
                 buffer_id TEXT NOT NULL,
                 msg_id TEXT NOT NULL,
                 emoji TEXT NOT NULL,
                 is_me INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS idx_matrix_reactions_msg ON matrix_reactions(buffer_id, msg_id);",
        );

        // Where each cached media file came from, for fetching it again once
        // it has expired or been cleared - see media_cache.rs. Only what the
        // file's own name cannot say: an encrypted file's key, an avatar's URL.
        // What the window last showed: every conversation and rail entry, so
        // the next start can show them at once, before any account has
        // connected - see Runtime::restore_layout.
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS known_buffers (id TEXT PRIMARY KEY, data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS known_groups (id TEXT PRIMARY KEY, data TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS known_folders (account_id TEXT PRIMARY KEY, data TEXT NOT NULL);",
        );

        // A warning the service put on a conversation, and whether it has been
        // dismissed: what keeps a banner over the conversation until it is, across
        // a restart - see backend/steam/notices.rs.
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS buffer_notices (
                 buffer_id TEXT NOT NULL,
                 notice_id TEXT NOT NULL,
                 state TEXT NOT NULL,
                 PRIMARY KEY (buffer_id, notice_id)
             );",
        );

        // What each person on a Steam account was last called, by their number: so a start shows
        // names, and not numbers until Steam has said who they are - see backend/steam/friends.rs.
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS steam_names (
                 account_id TEXT NOT NULL,
                 steamid INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 PRIMARY KEY (account_id, steamid)
             );",
        );

        // Messages the service deletes at a set time - Google Chat with history off keeps a message 24 hours -
        // and when: what takes them out of scrollback when the server does, across a restart. See
        // backend/googlechat/retention.rs.
        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS message_expiry (
                 buffer_id TEXT NOT NULL,
                 msg_id TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 PRIMARY KEY (buffer_id, msg_id)
             );
             CREATE INDEX IF NOT EXISTS message_expiry_at ON message_expiry (expires_at);",
        );

        let _ = conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS media_sources (
                 path TEXT PRIMARY KEY,
                 source TEXT NOT NULL
             );
             -- Whose media it is, so it can go with the account. A table of its own, which an older moho passes over.
             CREATE TABLE IF NOT EXISTS media_source_accounts (
                 path TEXT NOT NULL,
                 account TEXT NOT NULL,
                 PRIMARY KEY (path, account)
             );",
        );

        // One-time repair of the counts the old arithmetic left behind.
        //
        // They cannot be corrected, only cleared: what is stored is a running
        // total with no record of what it was counting, so there is nothing to
        // recompute it from. Clearing them puts every Matrix message at zero,
        // and the table above refills honestly as reactions are seen again.
        // Losing a real reaction count is a smaller wrong than showing 33,224
        // of them, and only Matrix is touched - Discord's counts come from its
        // own message snapshots and were never inflated.
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap_or(0);
        if version < 1 {
            match conn.execute("UPDATE messages SET reactions = '[]' WHERE buffer_id LIKE 'matrix:%' AND reactions <> '[]'", []) {
                Ok(n) if n > 0 => tracing::info!("scrollback: cleared inflated reaction counts on {n} Matrix message(s)"),
                Ok(_) => {}
                Err(e) => tracing::warn!("scrollback: could not clear old reaction counts: {e}"),
            }
            let _ = conn.execute_batch("PRAGMA user_version = 1;");
        }

        // One-time move of Sneedchat's cached attachments out of the text.
        //
        // They used to be written into the message body as a `file://` link,
        // and the window drew any such link as a picture - which let anybody
        // type one and have the reader's computer load a file of their
        // choosing (#247). The window now takes no local path from text, and
        // a cached file is an attachment; rows written before that are moved
        // across here so their pictures still show.
        if version < 2 {
            match move_cached_links_to_attachments(&conn) {
                Ok(n) if n > 0 => tracing::info!("scrollback: moved {n} cached Sneedchat picture(s) from message text to attachments"),
                Ok(_) => {}
                Err(e) => tracing::warn!("scrollback: could not move cached pictures to attachments: {e}"),
            }
            let _ = conn.execute_batch("PRAGMA user_version = 2;");
        }

        Ok(Self { conn: Mutex::new(conn), log_holds_plaintext: Default::default() })
    }

    /// The reactions on one message, counted from the events on record.
    ///
    /// The single place that turns reaction events into the numbers a client
    /// draws, so add and remove cannot disagree about what a count means.
    fn recount_matrix_reactions(conn: &Connection, buffer_id: &str, msg_id: &str) -> Result<Vec<Reaction>> {
        let mut stmt = conn.prepare(
            "SELECT emoji, COUNT(*), MAX(is_me) FROM matrix_reactions
             WHERE buffer_id = ?1 AND msg_id = ?2
             GROUP BY emoji ORDER BY MIN(rowid)",
        )?;
        let rows = stmt.query_map(params![buffer_id, msg_id], |row| {
            Ok(Reaction {
                emoji: row.get(0)?,
                count: row.get(1)?,
                me: row.get::<_, i64>(2)? != 0,
                // Matrix reactions are Unicode text, which the client draws as
                // text and never consults this for.
                animated: false,
            })
        })?;
        let reactions: Vec<Reaction> = rows.collect::<rusqlite::Result<_>>()?;
        let json = serde_json::to_string(&reactions)?;
        conn.execute("UPDATE messages SET reactions = ?1 WHERE buffer_id = ?2 AND msg_id = ?3", params![json, buffer_id, msg_id])?;
        Ok(reactions)
    }

    /// Record one Matrix reaction event and return the message's reactions.
    ///
    /// `None` means this exact event was already counted, which is the whole
    /// point: a replayed timeline changes nothing and the client is told
    /// nothing, rather than being told a larger number.
    pub fn matrix_reaction_add(&self, event_id: &str, buffer_id: &str, msg_id: &str, emoji: &str, is_me: bool) -> Result<Option<Vec<Reaction>>> {
        let conn = self.conn.lock().unwrap();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO matrix_reactions (event_id, buffer_id, msg_id, emoji, is_me) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![event_id, buffer_id, msg_id, emoji, is_me as i64],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        Ok(Some(Self::recount_matrix_reactions(&conn, buffer_id, msg_id)?))
    }

    /// Forget a redacted reaction, returning where it was and what is left.
    ///
    /// `None` for an event that was never a reaction we counted, which is how
    /// the caller tells a reaction redaction from a message deletion.
    pub fn matrix_reaction_remove(&self, event_id: &str) -> Result<Option<(String, String, Vec<Reaction>)>> {
        let conn = self.conn.lock().unwrap();
        let found: Option<(String, String)> = conn
            .query_row("SELECT buffer_id, msg_id FROM matrix_reactions WHERE event_id = ?1", params![event_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        let Some((buffer_id, msg_id)) = found else { return Ok(None) };
        conn.execute("DELETE FROM matrix_reactions WHERE event_id = ?1", params![event_id])?;
        let reactions = Self::recount_matrix_reactions(&conn, &buffer_id, &msg_id)?;
        Ok(Some((buffer_id, msg_id, reactions)))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_message(
        &self,
        buffer_id: &str,
        msg_id: &str,
        from: &str,
        body: &str,
        ts: i64,
        is_action: bool,
        is_highlight: bool,
        kind: &str,
        reply_to: Option<&ReplyPreview>,
        initial_reactions: &[Reaction],
        is_own: bool,
        avatar_url: Option<&str>,
        embeds: &[Embed],
        attachments: &[Attachment],
        sender_id: Option<&str>,
        html: Option<&str>,
        buffer_kind: &str,
        sender_color: Option<&str>,
        badges: &[crate::backend::kick::api::Badge],
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        // Live messages are always freshly created with no reactions yet
        // (the column's own schema default, '[]', already covers that) -
        // this only matters for history backfill, which sees whatever
        // Discord's message-list response already reports.
        let reactions_json = if initial_reactions.is_empty() { None } else { Some(serde_json::to_string(initial_reactions)?) };
        let embeds_json = if embeds.is_empty() { None } else { Some(serde_json::to_string(embeds)?) };
        let attachments_json = if attachments.is_empty() { None } else { Some(serde_json::to_string(attachments)?) };
        let inserted = conn.execute(
            // OR IGNORE against the (buffer_id, msg_id) index: recording the
            // same message twice is a backend replaying history it already
            // has, and the right answer is to keep the copy already stored.
            "INSERT OR IGNORE INTO messages (msg_id, buffer_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, buffer_kind, sender_color, badges, reply_is_thread, reply_forwarded, reply_thread_root, reply_chat)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, COALESCE(?12, '[]'), ?13, ?14, COALESCE(?15, '[]'), ?16, COALESCE(?17, '[]'), ?18, ?19, ?20, COALESCE(?21, '[]'), ?22, ?23, ?24, ?25)",
            params![
                msg_id,
                buffer_id,
                from,
                body,
                ts,
                is_action as i32,
                is_highlight as i32,
                kind,
                reply_to.map(|r| r.id.as_str()),
                reply_to.map(|r| r.from.as_str()),
                reply_to.map(|r| r.body.as_str()),
                reactions_json,
                is_own as i32,
                avatar_url,
                embeds_json,
                sender_id,
                attachments_json,
                html,
                buffer_kind,
                sender_color,
                serde_json::to_string(badges).ok(),
                reply_to.is_some_and(|r| r.thread) as i32,
                reply_to.is_some_and(|r| r.forwarded) as i32,
                reply_to.and_then(|r| r.thread_root.as_deref()),
                reply_to.and_then(|r| r.chat.as_deref()),
            ],
        )?;
        // Whether this was actually new. The insert has always ignored a
        // repeat; saying so is what lets a caller tell "stored" from "already
        // had it", which is the difference between announcing a message once
        // and announcing it again every time a backend replays its history.
        Ok(inserted > 0)
    }

    /// A live edit (Discord's MESSAGE_UPDATE) - updates the body of an
    /// already-recorded message in place and flags it edited. Returns
    /// false (a harmless no-op for the caller) if the message was never
    /// recorded locally in the first place - editing something outside
    /// our loaded history isn't something there's a visible row to update.
    pub fn update_message_body(&self, buffer_id: &str, msg_id: &str, body: &str, embeds: &[Embed], attachments: &[Attachment]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        // The words it is replacing are kept, so the edit's history can be shown. The same words again (a service that
        // repeats an edit) are no new version.
        let before: Option<String> = conn
            .query_row("SELECT body FROM messages WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id], |r| r.get(0))
            .optional()?;
        if let Some(before) = before.filter(|b| b != body) {
            conn.execute(
                "INSERT INTO message_edits (buffer_id, msg_id, body, replaced_at) VALUES (?1, ?2, ?3, ?4)",
                params![buffer_id, msg_id, before, chrono::Utc::now().timestamp()],
            )?;
        }
        let embeds_json = serde_json::to_string(embeds)?;
        let attachments_json = serde_json::to_string(attachments)?;
        let rows = conn.execute(
            "UPDATE messages SET body = ?1, edited = ?6, embeds = ?4, attachments = ?5 WHERE buffer_id = ?2 AND msg_id = ?3",
            params![body, buffer_id, msg_id, embeds_json, attachments_json, chrono::Utc::now().timestamp().max(2)],
        )?;
        Ok(rows > 0)
    }

    /// Updates or clears a message's stored HTML (used when a formatted message is edited).
    pub fn set_message_html(&self, buffer_id: &str, msg_id: &str, html: Option<&str>) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute(
            "UPDATE messages SET html = ?1 WHERE buffer_id = ?2 AND msg_id = ?3",
            params![html, buffer_id, msg_id],
        )?;
        Ok(rows > 0)
    }

    /// A message's earlier versions, oldest first: what it said, and when that was replaced (unix seconds).
    pub fn edit_history(&self, buffer_id: &str, msg_id: &str) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT body, replaced_at FROM message_edits WHERE buffer_id = ?1 AND msg_id = ?2 ORDER BY rowid")?;
        let rows = stmt.query_map(params![buffer_id, msg_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Like update_message_body, but doesn't set `edited` - for backend-
    /// internal rewrites of a message's own body (e.g. backend/sneedchat's
    /// attachment-link resolution swapping in a Tor-fetched local copy
    /// once ready) that aren't a real user edit and shouldn't show an
    /// "(edited)" label.
    /// Renames the thing a message points at, without touching the message.
    ///
    /// For a forward, whose author is not in what the service sent and has to
    /// be read afterwards - see backend/discord's name_forward.
    pub fn rename_reply_from(&self, buffer_id: &str, msg_id: &str, from: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE messages SET reply_to_from = ?1 WHERE buffer_id = ?2 AND msg_id = ?3",
            params![from, buffer_id, msg_id],
        )?;
        Ok(changed > 0)
    }

    /// Puts a sender's badges on a message already stored without them, without marking it changed.
    pub fn set_badges(&self, buffer_id: &str, msg_id: &str, badges: &[crate::backend::kick::api::Badge]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(badges)?;
        let changed = conn.execute(
            "UPDATE messages SET badges = ?1 WHERE buffer_id = ?2 AND msg_id = ?3 AND (badges IS NULL OR badges = '[]')",
            params![json, buffer_id, msg_id],
        )?;
        Ok(changed > 0)
    }

    /// Fills in who and what a reply answered, once that has been looked up.
    pub fn set_reply_text(&self, buffer_id: &str, msg_id: &str, from: &str, body: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE messages SET reply_to_from = ?1, reply_to_body = ?2 WHERE buffer_id = ?3 AND msg_id = ?4",
            params![from, body, buffer_id, msg_id],
        )?;
        Ok(changed > 0)
    }

    /// Puts the cards on a message without marking it edited: a link being
    /// described after the fact is not something its sender did.
    pub fn set_message_embeds(&self, buffer_id: &str, msg_id: &str, embeds: &[Embed]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(embeds)?;
        let rows = conn.execute(
            "UPDATE messages SET embeds = ?1 WHERE buffer_id = ?2 AND msg_id = ?3",
            params![json, buffer_id, msg_id],
        )?;
        Ok(rows > 0)
    }

    pub fn update_message_body_silent(&self, buffer_id: &str, msg_id: &str, body: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute("UPDATE messages SET body = ?1 WHERE buffer_id = ?2 AND msg_id = ?3", params![body, buffer_id, msg_id])?;
        Ok(rows > 0)
    }

    /// Rewrites a message stored in the old shape, where attachments were
    /// links appended to its text: the text without them, and the list. Not
    /// an edit, so not marked as one.
    pub fn repair_message_media(&self, buffer_id: &str, msg_id: &str, body: &str, attachments: &[Attachment]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(attachments)?;
        let rows = conn.execute(
            "UPDATE messages SET body = ?1, attachments = ?2 WHERE buffer_id = ?3 AND msg_id = ?4",
            params![body, json, buffer_id, msg_id],
        )?;
        Ok(rows > 0)
    }

    /// Replaces a message's attachment list without touching its text or
    /// marking it edited - for a cached preview arriving, or links being
    /// re-signed after they expired. Neither is a change the sender made.
    pub fn update_message_attachments(&self, buffer_id: &str, msg_id: &str, attachments: &[Attachment]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(attachments)?;
        let rows = conn.execute(
            "UPDATE messages SET attachments = ?1 WHERE buffer_id = ?2 AND msg_id = ?3",
            params![json, buffer_id, msg_id],
        )?;
        Ok(rows > 0)
    }

    /// Discord's MESSAGE_DELETE - removes the row outright (Discord's own
    /// clients don't show a tombstone either, they just remove it).
    /// Deletes everything kept for a buffer: its messages, and the reactions
    /// and live cards that hang off them. Answers the deleted messages'
    /// bodies, so the caller can delete files they point at.
    pub fn forget_buffer(&self, buffer_id: &str) -> Result<Vec<String>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let bodies: Vec<String> = {
            // The attachments as well as the text: a cached Sneedchat file is
            // named by its attachment now, and only in the text in rows
            // written before that (see the version 2 migration).
            let mut stmt = tx.prepare("SELECT body || char(10) || attachments FROM messages WHERE buffer_id = ?1")?;
            let rows = stmt.query_map(params![buffer_id], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        tx.execute("DELETE FROM messages WHERE buffer_id = ?1", params![buffer_id])?;
        tx.execute("DELETE FROM matrix_reactions WHERE buffer_id = ?1", params![buffer_id])?;
        tx.execute("DELETE FROM live_cards WHERE buffer_id = ?1", params![buffer_id])?;
        tx.execute("DELETE FROM message_edits WHERE buffer_id = ?1", params![buffer_id])?;
        tx.commit()?;
        Ok(bodies)
    }

    /// Keeps a message the service has removed, marked as removed. Answers
    /// whether it was here to mark.
    pub fn mark_moderated(&self, buffer_id: &str, msg_id: &str, why: &crate::model::Moderated) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(why)?;
        let rows = conn.execute("UPDATE messages SET moderated = ?3 WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id, json])?;
        Ok(rows > 0)
    }

    /// Marks everything one person said in a conversation as removed, and answers
    /// which messages that was. Twitch does this to a person's messages when it
    /// times them out or bans them: no message is named, the person is.
    pub fn mark_moderated_by_sender(&self, buffer_id: &str, sender_id: &str, why: &crate::model::Moderated) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(why)?;
        let mut stmt = conn.prepare("SELECT msg_id FROM messages WHERE buffer_id = ?1 AND sender_id = ?2 AND kind = 'chat' AND moderated IS NULL")?;
        let ids: Vec<String> = stmt.query_map(params![buffer_id, sender_id], |row| row.get::<_, String>(0))?.filter_map(|r| r.ok()).collect();
        drop(stmt);
        for id in &ids {
            conn.execute("UPDATE messages SET moderated = ?3 WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, id, json])?;
        }
        Ok(ids)
    }

    pub fn delete_message(&self, buffer_id: &str, msg_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let rows = conn.execute("DELETE FROM messages WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id])?;
        conn.execute("DELETE FROM message_expiry WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id])?;
        // What it said before it was edited goes with it: a message taken back or expired is not to be read there.
        conn.execute("DELETE FROM message_edits WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id])?;
        Ok(rows > 0)
    }

    /// Notes when the service will delete a message (unix seconds), so it leaves scrollback then too.
    pub fn note_expiry(&self, buffer_id: &str, msg_id: &str, expires_at: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO message_expiry (buffer_id, msg_id, expires_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (buffer_id, msg_id) DO UPDATE SET expires_at = excluded.expires_at",
            params![buffer_id, msg_id, expires_at],
        )?;
        Ok(())
    }

    /// The messages whose time is up, as (buffer id, message id), for buffers whose ids begin with `prefix`.
    pub fn expired_messages(&self, prefix: &str, now: i64) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT buffer_id, msg_id FROM message_expiry WHERE expires_at <= ?1 AND substr(buffer_id, 1, length(?2)) = ?2")?;
        let rows = stmt.query_map(params![now, prefix], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    /// Forgets a message's expiry - it is gone, or it turned out not to be going.
    pub fn forget_expiry(&self, buffer_id: &str, msg_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM message_expiry WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id])?;
        Ok(())
    }

    /// Applies one reaction add/remove to a message's stored tally and
    /// returns the updated reaction list (None if the message isn't
    /// recorded locally). Discord's REACTION_ADD/REMOVE events are
    /// per-user-per-emoji, not a full snapshot, so this accumulates
    /// incrementally rather than replacing the whole list each time.
    /// Replaces a message's reactions outright. Answers whether the message
    /// was there to change, so a caller can stay quiet about one it does not
    /// have - a moderator clearing reactions on something older than this
    /// client's scrollback is not an error.
    pub fn set_reactions(&self, buffer_id: &str, msg_id: &str, reactions: &[Reaction]) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let json = serde_json::to_string(reactions)?;
        let changed = conn.execute(
            "UPDATE messages SET reactions = ?3 WHERE buffer_id = ?1 AND msg_id = ?2",
            params![buffer_id, msg_id, json],
        )?;
        Ok(changed > 0)
    }

    pub fn update_reaction(&self, buffer_id: &str, msg_id: &str, emoji: &str, is_me: bool, add: bool) -> Result<Option<Vec<Reaction>>> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<String> = conn
            .query_row("SELECT reactions FROM messages WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id], |row| row.get(0))
            .optional()?;
        let Some(existing) = existing else { return Ok(None) };
        let mut reactions: Vec<Reaction> = serde_json::from_str(&existing).unwrap_or_default();

        if let Some(r) = reactions.iter_mut().find(|r| r.emoji == emoji) {
            if add {
                r.count += 1;
            } else {
                r.count -= 1;
            }
            if is_me {
                r.me = add;
            }
        } else if add {
            // animated defaults false here rather than being threaded
            // through from the live gateway event - a brand-new reaction
            // (never seen on this message before) is a rare first-add,
            // and the next full backlog fetch/reconnect re-syncs it with
            // the real value from the message's own snapshot (see
            // extract_reactions in backend/discord/messages.rs, which does know
            // it) - not worth widening this incremental-update path just
            // for that narrow a window.
            reactions.push(Reaction { emoji: emoji.to_string(), count: 1, me: is_me, animated: false });
        }
        reactions.retain(|r| r.count > 0);

        let json = serde_json::to_string(&reactions)?;
        conn.execute("UPDATE messages SET reactions = ?1 WHERE buffer_id = ?2 AND msg_id = ?3", params![json, buffer_id, msg_id])?;
        Ok(Some(reactions))
    }

    /// Whether this buffer has ever recorded anything - the seed-once guard
    /// for Discord's history backfill (see backend/discord/history.rs): a buffer
    /// with any messages already (from a prior backfill or from having
    /// seen live traffic) is left alone rather than re-fetched, since
    /// there's no per-message dedup against Discord's own message ids here.
    /// Moves everything said in one buffer to another name.
    ///
    /// A buffer's identity here is its name, so a channel that renames itself
    /// is a different buffer as far as storage is concerned - and its history
    /// would be stranded under a name nobody is in. Returns how many messages
    /// moved, which is worth logging: a rename that silently moved nothing is
    /// the shape of this going wrong.
    pub fn move_buffer(&self, old_id: &str, new_id: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        // OR IGNORE rather than a plain UPDATE: the destination may already
        // hold a message with the same id if the server sent anything under
        // the new name before the rename was processed, and a primary-key
        // collision would abort the whole move.
        let moved = conn.execute(
            "UPDATE OR IGNORE messages SET buffer_id = ?2 WHERE buffer_id = ?1",
            params![old_id, new_id],
        )?;
        // A warning on the conversation goes with it.
        conn.execute("UPDATE OR IGNORE buffer_notices SET buffer_id = ?2 WHERE buffer_id = ?1", params![old_id, new_id])?;
        // And so does when its messages are due to go.
        conn.execute("UPDATE OR IGNORE message_expiry SET buffer_id = ?2 WHERE buffer_id = ?1", params![old_id, new_id])?;
        Ok(moved)
    }

    pub fn has_messages(&self, buffer_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE buffer_id = ?1)", params![buffer_id], |row| row.get(0))?;
        Ok(exists)
    }

    /// Which of `ids` this buffer already stores.
    ///
    /// `msg_id` carries no uniqueness constraint - append_message is a plain
    /// INSERT, because every normal write path is already known not to
    /// overlap (live gateway messages are new by definition, and
    /// extend_history pages strictly older than the oldest stored id).
    /// Re-reading a range that was already stored is the one case that can
    /// overlap, so it has to ask first or it would duplicate the lot.
    pub fn existing_msg_ids(&self, buffer_id: &str, ids: &[&str]) -> Result<HashSet<String>> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let conn = self.conn.lock().unwrap();
        let placeholders = std::iter::repeat_n("?", ids.len()).collect::<Vec<_>>().join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT msg_id FROM messages WHERE buffer_id = ?1 AND msg_id IN ({placeholders})"
        ))?;
        let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(ids.len() + 1);
        params.push(&buffer_id);
        for id in ids {
            params.push(id);
        }
        let found = stmt
            .query_map(params.as_slice(), |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<String>>>()?;
        Ok(found)
    }

    /// Most recent message timestamp for a buffer, 0 if none - seeds
    /// Buffer::last_activity_ts when a buffer is (re)created so activity
    /// sorting reflects persisted scrollback immediately, not just
    /// messages seen since the current daemon process started.
    pub fn last_activity(&self, buffer_id: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let ts: i64 = conn.query_row("SELECT COALESCE(MAX(ts), 0) FROM messages WHERE buffer_id = ?1", params![buffer_id], |row| row.get(0))?;
        Ok(ts)
    }

    /// The oldest stored message's own protocol id for a buffer (Discord's
    /// backfill/extend_history use this as the `msg_id` in their own
    /// snowflake form) - what backend::discord::extend_history pages
    /// further back from. None if the buffer has nothing stored yet.
    pub fn oldest_msg_id(&self, buffer_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let id = conn
            .query_row("SELECT msg_id FROM messages WHERE buffer_id = ?1 ORDER BY ts ASC LIMIT 1", params![buffer_id], |row| row.get(0))
            .optional()?;
        Ok(id)
    }

    /// Who has written in an account's conversations under a name containing
    /// `query` (any case): their sender id and the name last used, most
    /// recently heard from first. For finding somebody to invite when the
    /// service has no directory to search.
    pub fn senders_matching(&self, account_id: &str, query: &str, limit: i64) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let prefix = format!("{}|%", account_id.replace('%', "\\%").replace('_', "\\_"));
        let needle = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
        let mut stmt = conn.prepare(
            "SELECT sender_id, from_nick FROM messages
             WHERE buffer_id LIKE ?1 ESCAPE '\\' AND sender_id IS NOT NULL AND sender_id != ''
               AND from_nick LIKE ?2 ESCAPE '\\'
             GROUP BY sender_id ORDER BY MAX(ts) DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![prefix, needle, limit.max(1)], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// When the oldest message this buffer holds was sent (unix seconds): where an archive that pages by time goes back from.
    pub fn oldest_ts(&self, buffer_id: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        let ts = conn.query_row("SELECT ts FROM messages WHERE buffer_id = ?1 ORDER BY ts ASC LIMIT 1", params![buffer_id], |row| row.get(0)).optional()?;
        Ok(ts)
    }

    /// The most recent message this buffer holds, and whether it is the account's own.
    pub fn newest_msg(&self, buffer_id: &str) -> Result<Option<(String, bool)>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT msg_id, is_own FROM messages WHERE buffer_id = ?1 AND msg_id IS NOT NULL ORDER BY ts DESC LIMIT 1",
                params![buffer_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0)),
            )
            .optional()?;
        Ok(row)
    }

    /// The ids of the account's own messages in these buffers from `since` (Unix seconds) on, newest first, at most
    /// `limit`.
    pub fn own_message_ids_since(&self, buffer_ids: &[String], since: i64, limit: usize) -> Result<Vec<String>> {
        let mut found = Vec::new();
        if buffer_ids.is_empty() {
            return Ok(found);
        }
        let conn = self.conn.lock().unwrap();
        for chunk in buffer_ids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT msg_id FROM messages WHERE is_own = 1 AND ts >= ? AND msg_id IS NOT NULL AND buffer_id IN ({marks}) ORDER BY ts DESC LIMIT {limit}");
            let mut args: Vec<&dyn rusqlite::ToSql> = vec![&since];
            args.extend(chunk.iter().map(|b| b as &dyn rusqlite::ToSql));
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(args.as_slice(), |row| row.get::<_, String>(0))?;
            for id in rows {
                found.push(id?);
            }
            if found.len() >= limit {
                break;
            }
        }
        Ok(found)
    }

    /// The most recent message this buffer holds, for asking a service what
    /// has happened since.
    pub fn newest_msg_id(&self, buffer_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let id = conn
            .query_row("SELECT msg_id FROM messages WHERE buffer_id = ?1 ORDER BY ts DESC LIMIT 1", params![buffer_id], |row| row.get(0))
            .optional()?;
        Ok(id)
    }

    /// Oldest-first, matching store.c's getBacklog (query is DESC+LIMIT for
    /// "most recent N", then reversed before returning).
    /// One row of the message columns, read by name.
    ///
    /// By name rather than by position deliberately: this was positional, and
    /// adding a column silently moved every index after it - which broke the
    /// mentions query twice, each time by exactly one, each time invisibly.
    /// Every query below selects these columns under these names, so a column
    /// added at the end of a select list now costs nothing here.
    fn row_to_message(buffer_id: &str, row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
        let reply_to_id: Option<String> = row.get("reply_to_id")?;
        let reply_to = reply_to_id.map(|id| ReplyPreview {
            id,
            from: row.get::<_, Option<String>>("reply_to_from").ok().flatten().unwrap_or_default(),
            body: row.get::<_, Option<String>>("reply_to_body").ok().flatten().unwrap_or_default(),
            thread: row.get::<_, Option<i64>>("reply_is_thread").ok().flatten().unwrap_or(0) != 0,
            forwarded: row.get::<_, Option<i64>>("reply_forwarded").ok().flatten().unwrap_or(0) != 0,
            thread_root: row.get::<_, Option<String>>("reply_thread_root").ok().flatten(),
            chat: row.get::<_, Option<String>>("reply_chat").ok().flatten() });
        let json_column = |name: &str| -> String {
            row.get::<_, Option<String>>(name).ok().flatten().unwrap_or_else(|| "[]".to_string())
        };
        let reactions: Vec<Reaction> = serde_json::from_str(&json_column("reactions")).unwrap_or_default();
        let embeds: Vec<Embed> = serde_json::from_str(&json_column("embeds")).unwrap_or_default();
        let mut attachments: Vec<Attachment> = serde_json::from_str(&json_column("attachments")).unwrap_or_default();
        drop_missing_local_copies(&mut attachments);
        let badges = serde_json::from_str(&json_column("badges")).unwrap_or_default();
        let components = serde_json::from_str(&json_column("components")).unwrap_or_default();
        let moderated = row.get::<_, Option<String>>("moderated").ok().flatten().and_then(|json| serde_json::from_str(&json).ok());
        Ok(Message {
            id: row.get::<_, Option<String>>("msg_id")?.unwrap_or_default(),
            buffer_id: buffer_id.to_string(),
            from: row.get::<_, Option<String>>("from_nick")?.unwrap_or_default(),
            body: row.get::<_, Option<String>>("body")?.unwrap_or_default(),
            ts: row.get("ts")?,
            is_action: row.get::<_, i64>("is_action")? != 0,
            is_highlight: row.get::<_, i64>("is_highlight")? != 0,
            kind: row.get::<_, Option<String>>("kind")?.unwrap_or_else(|| "chat".to_string()),
            reply_to,
            edited: row.get::<_, i64>("edited")? != 0,
            // The column is 0 for never edited, 1 for edited at a time nobody
            // wrote down, and a Unix time past that: no schema change for it.
            edited_ts: Some(row.get::<_, i64>("edited")?).filter(|&v| v > 1),
            reactions,
            is_own: row.get::<_, i64>("is_own")? != 0,
            avatar_url: row.get("avatar_url")?,
            embeds,
            attachments,
            sender_id: row.get("sender_id")?,
            sender_color: row.get("sender_color")?,
            badges,
            html: row.get("html")?,
            components,
            moderated,
            delivery: row.get::<_, Option<String>>("delivery").ok().flatten(),
        })
    }

    pub fn get_backlog(&self, buffer_id: &str, before: i64, limit: i64) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let limit = if limit > 0 { limit } else { 200 };
        let mut stmt = conn.prepare(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery
             FROM messages
             WHERE buffer_id = ?1 AND (?2 <= 0 OR ts < ?2)
             ORDER BY ts DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![buffer_id, before, limit], |row| Self::row_to_message(buffer_id, row))?;
        let mut out: Vec<Message> = rows.collect::<rusqlite::Result<_>>()?;
        out.reverse();
        Ok(out)
    }

    /// Puts the buttons and menus on a message that already exists.
    ///
    /// Its own call rather than another argument to `append_message`, which
    /// takes nineteen already: these belong to one service, are written by
    /// that service's backend immediately after the message lands, and adding
    /// a twentieth parameter would make every other backend say "no
    /// components" in a language none of them speak.
    pub fn set_components(&self, buffer_id: &str, msg_id: &str, components: &[crate::model::Component]) -> Result<()> {
        if components.is_empty() {
            return Ok(());
        }
        let json = serde_json::to_string(components)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE messages SET components = ?3 WHERE buffer_id = ?1 AND msg_id = ?2",
            params![buffer_id, msg_id, json],
        )?;
        Ok(())
    }

    /// Moves one of the account's own messages on to `state` (sent, delivered, read). Never backwards: a late delivery
    /// receipt does not undo a read. Answers whether it moved.
    pub fn set_delivery(&self, buffer_id: &str, msg_id: &str, state: &str) -> Result<bool> {
        let Some(rank) = crate::model::delivery_rank(state) else { return Ok(false) };
        let conn = self.conn.lock().unwrap();
        let now: Option<Option<String>> = conn
            .query_row("SELECT delivery FROM messages WHERE buffer_id = ?1 AND msg_id = ?2 AND is_own = 1", params![buffer_id, msg_id], |r| r.get(0))
            .optional()?;
        let Some(now) = now else { return Ok(false) };
        if now.as_deref().and_then(crate::model::delivery_rank).is_some_and(|r| r >= rank) {
            return Ok(false);
        }
        conn.execute("UPDATE messages SET delivery = ?3 WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id, state])?;
        Ok(true)
    }

    /// Takes the buttons off a message, for an edit that removed them.
    pub fn clear_components(&self, buffer_id: &str, msg_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE messages SET components = '[]' WHERE buffer_id = ?1 AND msg_id = ?2", params![buffer_id, msg_id])?;
        Ok(())
    }

    /// Who somebody is, from the last thing they said.
    ///
    /// Search filters are typed as names - "from:coty1911" - and Discord wants
    /// an id. Nothing else here keeps a name-to-id table, but every stored
    /// message carries both, so the most recent one somebody sent under that
    /// name is the answer. Scoped by buffer prefix so an account only ever
    /// resolves names against its own conversations.
    pub fn sender_id_by_nick(&self, buffer_prefix: &str, nick: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT sender_id FROM messages
             WHERE buffer_id LIKE ?1 || '%' AND from_nick = ?2 COLLATE NOCASE AND sender_id IS NOT NULL
             ORDER BY ts DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![buffer_prefix, nick])?;
        Ok(rows.next()?.map(|row| row.get::<_, String>(0)).transpose()?)
    }

    /// The conversation from one moment forward, oldest first.
    ///
    /// `get_backlog` reads backwards because that is what scrolling up wants.
    /// This is what a reader working their way back towards the present wants,
    /// after arriving in the middle of a conversation.
    pub fn messages_after(&self, buffer_id: &str, after: i64, limit: i64) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let limit = if limit > 0 { limit } else { 200 };
        let mut stmt = conn.prepare(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery
             FROM messages
             WHERE buffer_id = ?1 AND ts > ?2
               AND ts <= COALESCE((SELECT ts FROM messages WHERE buffer_id = ?1 AND ts > ?2 ORDER BY ts ASC LIMIT 1 OFFSET ?3 - 1), ts)
             ORDER BY ts ASC",
        )?;
        let rows = stmt.query_map(params![buffer_id, after, limit], |row| Self::row_to_message(buffer_id, row))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A window of conversation between two moments, oldest first.
    ///
    /// Paged by time rather than by offset: an export walks forward through a
    /// range that the backfill beside it may still be adding to, and an OFFSET
    /// into a table that is growing underneath the reader skips rows. Asking
    /// for "after the last one I saw" cannot.
    ///
    /// Times are whole seconds, so a page never stops in the middle of one: it
    /// runs past `limit` to the end of the last second it reached. Cut there,
    /// the rest of that second would be before the next page and never seen.
    ///
    /// `after` is exclusive and `until` inclusive, so passing the last
    /// timestamp of one page as the `after` of the next neither repeats a
    /// message nor drops one.
    pub fn messages_between(&self, buffer_id: &str, after: i64, until: i64, limit: i64) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let limit = if limit > 0 { limit } else { 500 };
        let mut stmt = conn.prepare(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery
             FROM messages
             WHERE buffer_id = ?1 AND ts > ?2
               AND ts <= MIN(?3, COALESCE((SELECT ts FROM messages WHERE buffer_id = ?1 AND ts > ?2 ORDER BY ts ASC LIMIT 1 OFFSET ?4 - 1), ?3))
             ORDER BY ts ASC",
        )?;
        let rows = stmt.query_map(params![buffer_id, after, until, limit], |row| Self::row_to_message(buffer_id, row))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many messages are held for a range, so an export can say how far
    /// along it is before it starts rather than counting as it goes.
    pub fn count_between(&self, buffer_id: &str, after: i64, until: i64) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE buffer_id = ?1 AND ts > ?2 AND ts <= ?3",
            params![buffer_id, after, until],
            |r| r.get(0),
        )?)
    }

    /// The oldest message held for a buffer, which is where a backfill has to
    /// start reaching back from.
    pub fn oldest_message_ts(&self, buffer_id: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row("SELECT MIN(ts) FROM messages WHERE buffer_id = ?1", params![buffer_id], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .unwrap_or(None))
    }

    /// The conversation either side of one moment, oldest first.
    ///
    /// `get_backlog` only ever reads backwards, which is right for scrolling
    /// up and wrong for arriving somewhere: a message shown with nothing after
    /// it looks like the end of the conversation, and the reader has no way to
    /// tell that it is not. Both halves rather than a wider backward read for
    /// the same reason.
    pub fn messages_around(&self, buffer_id: &str, ts: i64, span: i64) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let span = if span > 0 { span } else { 50 };
        const COLUMNS: &str = "msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery";

        let mut older = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM messages WHERE buffer_id = ?1 AND ts <= ?2 ORDER BY ts DESC LIMIT ?3"
        ))?;
        let rows = older.query_map(params![buffer_id, ts, span], |row| Self::row_to_message(buffer_id, row))?;
        let mut out: Vec<Message> = rows.collect::<rusqlite::Result<_>>()?;
        out.reverse();

        let mut newer = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM messages WHERE buffer_id = ?1 AND ts > ?2 ORDER BY ts ASC LIMIT ?3"
        ))?;
        let rows = newer.query_map(params![buffer_id, ts, span], |row| Self::row_to_message(buffer_id, row))?;
        out.extend(rows.collect::<rusqlite::Result<Vec<Message>>>()?);
        Ok(out)
    }
}

impl Store {
    /// Every message that mentioned this account, newest first, across all of
    /// its conversations.
    ///
    /// One query rather than a walk of every buffer: what makes an inbox worth
    /// having is that it answers "what wanted me" in one place, and the
    /// highlight flag is already recorded per message at the point it arrives -
    /// by the backend that knows whether a mention is real, which for
    /// Discord is its own resolved mentions array rather than a guess at the
    /// nickname.
    /// Mentions, from the messages themselves rather than from whatever
    /// conversations happen to be open.
    ///
    /// `known_channels` covers the rows written before messages recorded which
    /// kind of conversation they were said in - those have no `buffer_kind`,
    /// so the only thing that can vouch for them is the live buffer list, as
    /// this always used to do. Everything written since stands on its own and
    /// survives a restart, which is the point.
    pub fn mentions(&self, known_channels: &[String], limit: i64) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let limit = if limit > 0 { limit } else { 100 };
        let places = std::iter::repeat_n("?", known_channels.len()).collect::<Vec<_>>().join(",");
        let legacy = if known_channels.is_empty() {
            String::new()
        } else {
            format!(" OR (buffer_kind IS NULL AND buffer_id IN ({places}))")
        };
        let sql = format!(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery, buffer_id
             FROM messages
             WHERE is_highlight = 1 AND is_own = 0 AND (buffer_kind = 'channel'{legacy})
             ORDER BY ts DESC LIMIT ?"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut params: Vec<&dyn rusqlite::ToSql> = known_channels.iter().map(|b| b as &dyn rusqlite::ToSql).collect();
        params.push(&limit);
        let rows = stmt.query_map(params.as_slice(), |row| {
            // The buffer is read back per row rather than stamped from a
            // parameter, since unlike every other query here this one spans
            // conversations and each answer belongs to a different one.
            //
            // Index 20, after the twenty columns row_to_message reads - and a
            // number that has now been wrong twice. It said 17 (`html`), which
            // made every mention on a service that sends no HTML fail the
            // whole query with "Invalid column type Null"; adding sender_color
            // and badges moved it again. Nothing shows it: the page fills from
            // live messages too, so mentions appear to work and then vanish on
            // the next restart.
            //
            // The real fix is to stop counting - a named column, or a struct
            // that owns its own column list - and it is worth doing the next
            // time this query is touched.
            let buffer_id: String = row.get("buffer_id")?;
            Self::row_to_message(&buffer_id, row)
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Writes a transfer down, or updates the one already there.
    ///
    /// Every state it passes through, not only the end: a transfer interrupted
    /// by the daemon stopping should still be in the list afterwards, saying
    /// what happened to it, rather than having never existed.
    pub fn record_transfer(&self, t: &TransferRow) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO transfers (id, account_id, outgoing, peer, file_name, raw_name, size, received, state, path, error, ts, kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET received = ?8, state = ?9, path = ?10, error = ?11",
            params![
                t.id,
                t.account_id,
                t.outgoing as i32,
                t.peer,
                t.file_name,
                t.raw_name,
                t.size as i64,
                t.received as i64,
                t.state,
                t.path,
                t.error,
                t.ts,
                t.kind,
            ],
        )?;
        Ok(())
    }

    /// Writes a poll or prediction down, replacing the last state of it.
    ///
    /// The card on screen changes every few seconds while people vote; what
    /// is kept is the latest of it, so what is read back afterwards is how it
    /// finished rather than how it opened.
    pub fn record_live_card(&self, buffer_id: &str, kind: &str, card_id: &str, title: &str, body: &str, ts: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO live_cards (buffer_id, kind, card_id, title, body, ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(buffer_id, kind, card_id) DO UPDATE SET title = ?4, body = ?5",
            params![buffer_id, kind, card_id, title, body, ts],
        )?;
        Ok(())
    }

    pub fn set_notice_state(&self, buffer_id: &str, notice_id: &str, state: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO buffer_notices (buffer_id, notice_id, state) VALUES (?1, ?2, ?3)
             ON CONFLICT(buffer_id, notice_id) DO UPDATE SET state = ?3",
            params![buffer_id, notice_id, state],
        )?;
        Ok(())
    }

    /// The warnings of one account's conversations: each with its state, or
    /// none for a warning that was said in the log before anything recorded it.
    /// Found by the log line a warning leaves, which has an id of its own.
    pub fn account_notices(&self, account_id: &str) -> Result<Vec<(String, String, Option<String>)>> {
        let conn = self.conn.lock().unwrap();
        let like = format!("{account_id}|%");
        let mut stmt = conn.prepare(
            "SELECT m.buffer_id, m.msg_id, n.state FROM messages m
             LEFT JOIN buffer_notices n ON n.buffer_id = m.buffer_id AND n.notice_id = m.msg_id
             WHERE m.buffer_id LIKE ?1 AND m.msg_id LIKE 'notice:%'",
        )?;
        let rows = stmt.query_map(params![like], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// The polls or predictions this conversation has seen, newest first.
    pub fn live_cards(&self, buffer_id: &str, kind: &str, limit: i64) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT body, ts FROM live_cards WHERE buffer_id = ?1 AND kind = ?2 ORDER BY ts DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![buffer_id, kind, limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// The transfers worth remembering, newest first.
    pub fn recent_transfers(&self, limit: i64) -> Result<Vec<TransferRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, account_id, outgoing, peer, file_name, raw_name, size, received, state, path, error, ts, kind
             FROM transfers ORDER BY ts DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(TransferRow {
                id: row.get(0)?,
                account_id: row.get(1)?,
                outgoing: row.get::<_, i32>(2)? != 0,
                peer: row.get(3)?,
                file_name: row.get(4)?,
                raw_name: row.get(5)?,
                size: row.get::<_, i64>(6)? as u64,
                received: row.get::<_, i64>(7)? as u64,
                state: row.get(8)?,
                path: row.get(9)?,
                error: row.get(10)?,
                ts: row.get(11)?,
                kind: row.get(12)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    /// Takes transfers out of the record, by id. What they wrote to disk is not touched: this is the list, not the files.
    pub fn forget_transfers(&self, ids: &[String]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut drop = tx.prepare("DELETE FROM transfers WHERE id = ?1")?;
            for id in ids {
                drop.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drops the oldest transfers beyond `keep`.
    /// Replaces the saved layout - every buffer and rail entry - in one go.
    pub fn save_layout(&self, buffers: &[crate::model::Buffer], groups: &[crate::model::BufferGroup]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM known_buffers", [])?;
        tx.execute("DELETE FROM known_groups", [])?;
        {
            let mut put = tx.prepare("INSERT INTO known_buffers (id, data) VALUES (?1, ?2)")?;
            for b in buffers {
                put.execute(params![b.id, serde_json::to_string(b)?])?;
            }
            let mut put = tx.prepare("INSERT INTO known_groups (id, data) VALUES (?1, ?2)")?;
            for g in groups {
                put.execute(params![g.id, serde_json::to_string(g)?])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The saved layout, as last written. Rows that no longer read are
    /// skipped rather than failing the start.
    pub fn load_layout(&self) -> Result<(Vec<crate::model::Buffer>, Vec<crate::model::BufferGroup>)> {
        let conn = self.conn.lock().unwrap();
        let read = |table: &str| -> Result<Vec<String>> {
            let mut stmt = conn.prepare(&format!("SELECT data FROM {table}"))?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        };
        let buffers = read("known_buffers")?.iter().filter_map(|d| serde_json::from_str(d).ok()).collect();
        let groups = read("known_groups")?.iter().filter_map(|d| serde_json::from_str(d).ok()).collect();
        Ok((buffers, groups))
    }

    /// Replaces the saved folders of every account's rail entries, which are part of the layout.
    pub fn save_folders(&self, folders: &std::collections::HashMap<String, Vec<serde_json::Value>>) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM known_folders", [])?;
        for (account, list) in folders.iter().filter(|(_, l)| !l.is_empty()) {
            tx.execute("INSERT INTO known_folders (account_id, data) VALUES (?1, ?2)", params![account, serde_json::to_string(list)?])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The saved folders by account, as last written.
    pub fn load_folders(&self) -> Result<Vec<(String, Vec<serde_json::Value>)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT account_id, data FROM known_folders")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).filter_map(|(account, data)| Some((account, serde_json::from_str(&data).ok()?))).collect())
    }

    /// What the people on a Steam account were last called, by account number.
    pub fn steam_names(&self, account_id: &str) -> Result<Vec<(u32, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT steamid, name FROM steam_names WHERE account_id = ?1")?;
        let rows = stmt.query_map(params![account_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.filter_map(|r| r.ok()).filter_map(|(id, name)| Some((u32::try_from(id).ok()?, name))).collect())
    }

    /// Keeps what these people are called now, in place of what they were.
    pub fn remember_steam_names(&self, account_id: &str, names: &[(u32, String)]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut put = tx.prepare(
                "INSERT INTO steam_names (account_id, steamid, name) VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id, steamid) DO UPDATE SET name = excluded.name",
            )?;
            for (id, name) in names {
                put.execute(params![account_id, i64::from(*id), name])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Records where a cached media file came from, and whose account it was fetched with - see media_cache.rs.
    ///
    /// Sealed, because for an encrypted file it holds the key (#372, D15). A row an older version wrote is text, still
    /// opens, and is sealed the next time it is recorded.
    pub fn record_media_source(&self, path: &str, source: &serde_json::Value, account_id: &str) -> Result<()> {
        let label = media_source_label(path);
        let text = source.to_string();
        let conn = self.conn.lock().unwrap();
        let kept: Option<rusqlite::types::Value> =
            conn.query_row("SELECT source FROM media_sources WHERE path = ?1", params![path], |r| r.get(0)).optional()?;
        let put = || -> Result<()> {
            let tx = conn.unchecked_transaction()?;
            // This is called for every picture drawn, and nearly always says what is already there.
            if !matches!(&kept, Some(rusqlite::types::Value::Blob(b)) if crate::vault::open_value(&label, b).is_ok_and(|was| was == text.as_bytes())) {
                tx.execute(
                    "INSERT INTO media_sources (path, source) VALUES (?1, ?2)
                     ON CONFLICT(path) DO UPDATE SET source = excluded.source",
                    params![path, crate::vault::seal_value(&label, text.as_bytes())?],
                )?;
            }
            tx.execute("INSERT OR IGNORE INTO media_source_accounts (path, account) VALUES (?1, ?2)", params![path, account_id])?;
            tx.commit()?;
            Ok(())
        };
        if matches!(kept, Some(rusqlite::types::Value::Text(_))) {
            // The log is emptied by the next housekeeping pass, not here: a room of old pictures is many of these.
            self.log_holds_plaintext.store(true, std::sync::atomic::Ordering::Relaxed);
            overwriting(&conn, put)
        } else {
            put()
        }
    }

    /// Where a cached media file came from, if that was recorded.
    pub fn media_source(&self, path: &str) -> Result<Option<serde_json::Value>> {
        let kept: Option<rusqlite::types::Value> = {
            let conn = self.conn.lock().unwrap();
            conn.query_row("SELECT source FROM media_sources WHERE path = ?1", params![path], |r| r.get(0)).optional()?
        };
        Ok(match kept {
            Some(rusqlite::types::Value::Text(text)) => serde_json::from_str(&text).ok(),
            Some(rusqlite::types::Value::Blob(sealed)) => serde_json::from_slice(&crate::vault::open_value(&media_source_label(path), &sealed)?).ok(),
            _ => None,
        })
    }

    /// Deletes every stored message, everywhere, and gives the space back.
    ///
    /// What "clear chat history" in Settings means. The services that keep
    /// history themselves - Discord, Matrix, IRC with chathistory - load it
    /// again as somebody scrolls back; the rest is gone. Reactions and poll
    /// cards go with the messages they belonged to, and so does where the
    /// media in them came from, which for encrypted media is its key (#372,
    /// D15). `kept_folders` are the caches of what is not history, avatars and
    /// emotes: what is recorded of those stays, so they can be fetched again.
    pub fn clear_history(&self, kept_folders: &[std::path::PathBuf]) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let of_history = |path: &str| !kept_folders.iter().any(|folder| std::path::Path::new(path).starts_with(folder));
        let paths: Vec<String> =
            conn.prepare("SELECT path FROM media_sources")?.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        overwriting(&conn, || {
            for path in paths.iter().filter(|p| of_history(p)) {
                conn.execute("DELETE FROM media_sources WHERE path = ?1", params![path])?;
                conn.execute("DELETE FROM media_source_accounts WHERE path = ?1", params![path])?;
            }
            Ok(())
        })?;
        let removed = conn.execute("DELETE FROM messages", [])?;
        conn.execute("DELETE FROM matrix_reactions", [])?;
        conn.execute("DELETE FROM live_cards", [])?;
        conn.execute("DELETE FROM message_edits", [])?;
        // A full vacuum rather than the incremental one: this is one deliberate
        // act, and the point of it is the space.
        conn.execute_batch("VACUUM;")?;
        // In WAL mode the vacuum writes the rebuilt database into the -wal file
        // first, so until it is checkpointed the two files together are bigger
        // than before - which is what Settings, counting both, would report.
        // TRUNCATE folds it into the main file and empties the -wal.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(removed)
    }

    pub fn prune_transfers(&self, keep: i64) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM transfers WHERE id NOT IN (SELECT id FROM transfers ORDER BY ts DESC LIMIT ?1)",
            params![keep],
        )?)
    }

    /// Messages in one buffer whose text contains `query`.
    ///
    /// Deliberately a substring match rather than a word index: scrollback
    /// here is one SQLite table per client, the thing people search for is
    /// usually a fragment they half-remember, and a full-text index would have
    /// to be kept in step with every edit and deletion to earn its keep.
    ///
    /// Newest first, since a search for something said recently is the common
    /// case and a caller showing ten results wants those ten.
    pub fn search_messages(&self, buffer_id: &str, query: &str, limit: i64) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let limit = if limit > 0 { limit } else { 50 };
        // LIKE's own wildcards have to be neutralised, or searching for "50%"
        // silently matches everything beginning "50".
        let escaped = query.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        let mut stmt = conn.prepare(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery
             FROM messages
             WHERE buffer_id = ?1 AND body LIKE ?2 ESCAPE '\\'
             ORDER BY ts DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![buffer_id, pattern, limit], |row| Self::row_to_message(buffer_id, row))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

/// Forgets local copies that are no longer on disk.
///
/// The caches these paths point into are swept when they outgrow their size
/// caps, and the message that named a file keeps naming it long after it was
/// deleted. Handing a client a path to a file that is gone makes a perfectly
/// good attachment look broken, and - worse - look expired, since a missing
/// preview is indistinguishable from a lapsed link at the far end.
/// Bound to the file it is about, so one row's key cannot be put in another's place.
fn media_source_label(path: &str) -> String {
    format!("media-source:{path}")
}

/// Runs `change` with what it deletes and replaces overwritten in the database file, not only unlinked from it.
fn overwriting<T>(conn: &Connection, change: impl FnOnce() -> Result<T>) -> Result<T> {
    let set = |on: bool| conn.query_row(&format!("PRAGMA secure_delete = {}", if on { "ON" } else { "OFF" }), [], |_| Ok(()));
    set(true)?;
    let done = change();
    let _ = set(false);
    done
}

/// Moves the write-ahead log into the database and empties it: it holds pages as they were before.
fn empty_log(conn: &Connection) {
    if let Err(e) = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())) {
        tracing::debug!("scrollback: the log was not emptied: {e}");
    }
}

fn drop_missing_local_copies(attachments: &mut [Attachment]) {
    let gone = |p: &Option<String>| -> bool {
        let Some(p) = p.as_deref() else { return false };
        let Some(rest) = p.strip_prefix("file://") else { return false };
        // Telegram's and Stoat's are named before they are fetched, and fetched when the window asks (see
        // backend/telegram/media.rs and backend/stoat/media.rs): a file that is not there yet is the usual state of one,
        // not a sign it was swept.
        let path = std::path::Path::new(rest);
        let named_first = [crate::backend::telegram::media::MEDIA, crate::backend::telegram::media::AVATARS, crate::backend::stoat::media::MEDIA, crate::backend::stoat::media::AVATARS, crate::backend::fluxer::media::MEDIA, crate::backend::fluxer::media::AVATARS, crate::backend::mattermost::media::MEDIA, crate::backend::mattermost::media::AVATARS, crate::backend::googlechat::media::MEDIA, crate::backend::slack::media::MEDIA, crate::backend::slack::media::AVATARS, crate::backend::signal::media::MEDIA, crate::backend::signal::media::AVATARS];
        if path.parent().and_then(|d| d.file_name()).and_then(|n| n.to_str()).is_some_and(|n| named_first.contains(&n)) {
            return false;
        }
        !path.exists()
    };
    for att in attachments.iter_mut() {
        if gone(&att.thumbnail_path) {
            att.thumbnail_path = None;
        }
        if gone(&att.path) {
            att.path = None;
        }
    }
}

impl Store {
    /// A single message by id - used to build a ReplyPreview locally for
    /// protocols that (unlike Discord's `referenced_message`) only give a
    /// reply's target event id, not its content, inline with the reply
    /// itself (see backend/matrix/mod.rs's reply handling). Returns None
    /// both when the buffer/id genuinely doesn't exist and when it's
    /// aged out of local scrollback (prune_old_messages) - either way,
    /// callers fall back to a minimal reply preview with no body/from.
    /// The id of the newest message stored for a buffer.
    ///
    /// Used to say how far a room has been read, which is a claim about a
    /// specific message rather than about a time - so it has to be the id the
    /// service itself gave, not one generated here.
    pub fn newest_message_id(&self, buffer_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT msg_id FROM messages WHERE buffer_id = ?1 ORDER BY ts DESC, rowid DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(params![buffer_id], |row| row.get::<_, Option<String>>(0))?;
        Ok(rows.next().transpose()?.flatten())
    }

    /// A thread: the message it grew from, then everything said in it, oldest
    /// first.
    ///
    /// The root is included because a thread without the thing it is about is
    /// half a conversation - and it is fetched separately rather than by a
    /// clever join, because a room read into local scrollback may hold the
    /// replies without holding the root, and the reverse.
    pub fn thread_messages(&self, buffer_id: &str, root_id: &str) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery
             FROM messages
             WHERE buffer_id = ?1 AND ((reply_to_id = ?2 AND reply_is_thread = 1) OR reply_thread_root = ?2 OR msg_id = ?2)
             ORDER BY ts ASC, rowid ASC",
        )?;
        let rows = stmt.query_map(params![buffer_id, root_id], |row| Self::row_to_message(buffer_id, row))?;
        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn get_message(&self, buffer_id: &str, msg_id: &str) -> Result<Option<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT msg_id, from_nick, body, ts, is_action, is_highlight, kind, reply_to_id, reply_to_from, reply_to_body, edited, reactions, is_own, avatar_url, embeds, sender_id, attachments, html, sender_color, badges, reply_is_thread, reply_forwarded, components, reply_thread_root, reply_chat, moderated, delivery
             FROM messages
             WHERE buffer_id = ?1 AND msg_id = ?2",
        )?;
        let mut rows = stmt.query_map(params![buffer_id, msg_id], |row| Self::row_to_message(buffer_id, row))?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// Keeps only the `keep_per_buffer` most recent rows in each buffer -
    /// without this, scrollback grows forever (a busy channel left running
    /// for months is genuinely unbounded, not a one-time cost). Called
    /// periodically from main.rs, not just once at startup, so a buffer
    /// that's been open and active the whole time this process has been
    /// running still gets trimmed. `getBacklog`'s pagination is what
    /// re-fetches older history on demand were it ever needed beyond
    /// this - this only trims what's kept locally, it doesn't affect the
    /// server-side history for protocols that have their own (Discord).
    /// Returns the number of rows actually deleted.
    pub fn prune_old_messages(&self, keep_per_buffer: i64) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute(
            "DELETE FROM messages WHERE id IN (
                SELECT id FROM (
                    SELECT id, ROW_NUMBER() OVER (PARTITION BY buffer_id ORDER BY ts DESC) AS rn
                    FROM messages
                ) WHERE rn > ?1
            )",
            params![keep_per_buffer],
        )?;
        Ok(deleted)
    }

    /// Forgets everything stored for one account.
    ///
    /// Messages, cards, reactions and transfers. A removed account that leaves
    /// ten thousand of its messages in the database is not removed: they come
    /// back the moment an account is added under the same id, in buffers the
    /// new account may not even be in, and they are the old conversation
    /// rather than the new one.
    ///
    /// Matched on the buffer id, which begins with the account id and a pipe -
    /// the same shape every buffer on every protocol is named with - plus the
    /// account's own id for anything filed against it directly.
    pub fn forget_account(&self, account_id: &str) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let like = format!("{account_id}|%");
        let mut gone = 0;
        for table in ["messages", "live_cards", "matrix_reactions", "buffer_notices", "message_expiry"] {
            gone += conn.execute(
                &format!("DELETE FROM {table} WHERE buffer_id = ?1 OR buffer_id LIKE ?2"),
                params![account_id, like],
            )?;
        }
        // Transfers are filed against the account rather than a buffer: a DCC
        // send belongs to a connection, not to a channel.
        gone += conn.execute("DELETE FROM transfers WHERE account_id = ?1", params![account_id])?;
        // Where its media came from, keys included, unless another account here has had the same file. Rows from before
        // accounts were noted say whose they are in their text, except Matrix's: those cannot be told apart, so all of
        // them go with any Matrix account.
        overwriting(&conn, || {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM media_sources WHERE path IN (SELECT path FROM media_source_accounts WHERE account = ?1)
                 AND path NOT IN (SELECT path FROM media_source_accounts WHERE account <> ?1)",
                params![account_id],
            )?;
            tx.execute("DELETE FROM media_source_accounts WHERE account = ?1", params![account_id])?;
            tx.execute(
                "DELETE FROM media_sources WHERE typeof(source) = 'text' AND path NOT IN (SELECT path FROM media_source_accounts)
                 AND CASE WHEN json_valid(source) THEN json_extract(source, '$.account') = ?1
                     OR (?2 AND json_extract(source, '$.file') IS NOT NULL) ELSE 0 END",
                params![account_id, account_id.starts_with("matrix:")],
            )?;
            tx.commit()?;
            Ok(())
        })?;
        empty_log(&conn);
        Ok(gone)
    }

    /// Hands freed pages back to the OS until there are few enough left to
    /// stop caring - a no-op on a database that predates
    /// `auto_vacuum = INCREMENTAL` (see `open`'s doc comment).
    ///
    /// This used to reclaim a flat 200 pages, once, on a pass that had deleted
    /// something. At 4KB a page that is 800KB per housekeeping pass, against a
    /// live scrollback that was holding 10,196 free pages - 40MB - and gaining
    /// on every prune. Twelve days to give back what is already free, while
    /// more arrives, is a file that only grows.
    ///
    /// So it asks how much is free and keeps going until the answer is small,
    /// in chunks, taking the lock per chunk rather than for the whole run: the
    /// connection is behind one mutex, so a single long vacuum is a stall for
    /// every reader as well. Bounded per call, because giving back eighty
    /// megabytes at once is not worth blocking a housekeeping pass for when
    /// the next one is minutes away.
    ///
    /// Returns how many pages it handed back.
    pub fn incremental_vacuum(&self) -> Result<usize> {
        // ~2MB of work between chances for anybody else to use the database.
        const CHUNK_PAGES: i64 = 512;
        // A little slack left free on purpose: a database in steady use is
        // always freeing and reusing a few pages, and chasing the last of them
        // would mean vacuuming on every pass forever to no purpose.
        const KEEP_FREE: i64 = 256;
        // ~80MB, so one pass cannot run away on a database that has been
        // growing untended for months.
        const MAX_PAGES_PER_CALL: i64 = 20_000;

        if self.log_holds_plaintext.swap(false, std::sync::atomic::Ordering::Relaxed) {
            empty_log(&self.conn.lock().unwrap());
        }

        let mut reclaimed: i64 = 0;
        while reclaimed < MAX_PAGES_PER_CALL {
            let conn = self.conn.lock().unwrap();
            let free: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
            if free <= KEEP_FREE {
                break;
            }
            let take = CHUNK_PAGES.min(free - KEEP_FREE).min(MAX_PAGES_PER_CALL - reclaimed);
            // Stepped to completion rather than run with `execute_batch`,
            // which is how this quietly did almost nothing before. SQLite
            // implements this pragma as a statement that frees *one page per
            // step*; execute_batch steps once, so the old
            // `incremental_vacuum(200)` handed back a single 4KB page per
            // housekeeping pass, not the 200 it reads as. Measured: a freelist
            // of 534 fell by exactly one per call.
            let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({take})"))?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
            drop(rows);
            drop(stmt);
            // Dropped explicitly to say what the chunking is for: the next
            // iteration takes the lock again, and between the two anything
            // waiting on it gets a turn.
            drop(conn);
            reclaimed += take;
        }
        Ok(reclaimed as usize)
    }
}


/// Takes the daemon's own cached-file links out of stored message text and
/// makes them attachments - see the version 2 migration in `Store::open`.
///
/// Only links into the Sneedchat attachment cache, which only the daemon ever
/// wrote. Any other `file://` in a body was typed by somebody and stays text.
fn move_cached_links_to_attachments(conn: &Connection) -> Result<usize> {
    let rows: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, body, attachments FROM messages WHERE body LIKE '%file://%/sneedchat-attachments/%'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut moved = 0;
    for (id, body, attachments) in rows {
        let (text, found) = cached_links_in(&body);
        if found.is_empty() {
            continue;
        }
        let mut list: Vec<crate::model::Attachment> = serde_json::from_str(&attachments).unwrap_or_default();
        list.extend(found);
        conn.execute(
            "UPDATE messages SET body = ?1, attachments = ?2 WHERE id = ?3",
            params![text, serde_json::to_string(&list)?, id],
        )?;
        moved += 1;
    }
    Ok(moved)
}

/// The text without its cached-attachment links, and those links as
/// attachments.
fn cached_links_in(body: &str) -> (String, Vec<crate::model::Attachment>) {
    let mut text = String::with_capacity(body.len());
    let mut found = Vec::new();
    let mut rest = body;
    while let Some(at) = rest.find("file://") {
        text.push_str(&rest[..at]);
        let tail = &rest[at..];
        let end = tail.find(|c: char| c.is_whitespace() || c == '[' || c == ']').unwrap_or(tail.len());
        let link = &tail[..end];
        let path = link.trim_start_matches("file://");
        let parent = std::path::Path::new(path).parent().and_then(|p| p.file_name()).and_then(|n| n.to_str());
        let name = std::path::Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if parent == Some("sneedchat-attachments") && !name.is_empty() {
            let ext = name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase();
            found.push(crate::model::Attachment {
                kind: if matches!(ext.as_str(), "mp4" | "webm" | "mov" | "mkv") { "video" } else { "image" }.to_string(),
                filename: Some(name.to_string()),
                path: Some(link.to_string()),
                ..Default::default()
            });
        } else {
            text.push_str(link);
        }
        rest = &tail[end..];
    }
    text.push_str(rest);
    // An [img] that held only the link is now empty; it would draw nothing.
    let text = text.replace("[img][/img]", "").replace("[IMG][/IMG]", "");
    (text.trim().to_string(), found)
}

#[cfg(test)]
mod tests {
    use super::{drop_missing_local_copies, Store};
    use crate::model::Attachment;

    fn store() -> (Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "nobilis-store-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scrollback.db");
        let _ = std::fs::remove_file(&path);
        (Store::open(&path).expect("opening store"), dir)
    }

    #[test]
    fn paging_forward_by_time_loses_nothing_said_in_the_same_second() {
        let (s, dir) = store();
        // Three in second 1, five in second 2 (more than a page), one in second 3.
        for (i, ts) in [1, 1, 1, 2, 2, 2, 2, 2, 3].into_iter().enumerate() {
            s.append_message("b", &format!("m{i}"), "someone", "hello", ts, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
                .unwrap();
        }
        let walk = |page: &dyn Fn(i64) -> Vec<crate::model::Message>| {
            let (mut after, mut seen) = (0, 0);
            loop {
                let rows = page(after);
                let Some(last) = rows.last() else { return seen };
                assert!(last.ts > after);
                after = last.ts;
                seen += rows.len();
            }
        };
        assert_eq!(walk(&|after| s.messages_between("b", after, 3, 2).unwrap()), 9);
        assert_eq!(walk(&|after| s.messages_between("b", after, 2, 2).unwrap()), 8, "and not past the end");
        assert_eq!(walk(&|after| s.messages_after("b", after, 2).unwrap()), 9);
        assert_eq!(s.messages_after("b", 0, 1).unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn clearing_history_gives_the_space_back_at_once() {
        let (s, dir) = store();
        let body = "x".repeat(2000);
        for i in 0..500 {
            s.append_message("b", &format!("m{i}"), "someone", &body, i, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
                .unwrap();
        }
        // What Settings counts: the database and its write-ahead log.
        let size = || {
            ["scrollback.db", "scrollback.db-wal"]
                .iter()
                .map(|f| std::fs::metadata(dir.join(f)).map(|m| m.len()).unwrap_or(0))
                .sum::<u64>()
        };
        let before = size();
        assert!(before > 500 * 2000, "the fixture did not fill the database: {before}");
        assert_eq!(s.clear_history(&[]).unwrap(), 500);
        let after = size();
        assert!(after < before / 4, "clearing left {after} bytes of {before}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Every file of the database, looked through for text.
    fn on_disk(dir: &std::path::Path, text: &str) -> bool {
        ["scrollback.db", "scrollback.db-wal"].iter().any(|f| std::fs::read(dir.join(f)).unwrap_or_default().windows(text.len()).any(|w| w == text.as_bytes()))
    }

    /// D15. The plain row is what 1.7.1 wrote.
    #[test]
    fn where_media_came_from_is_sealed_as_it_is_written_and_old_rows_still_open() {
        let (s, dir) = store();
        let key = |k: &str| serde_json::json!({ "file": { "url": "mxc://example.org/a", "key": { "k": k } }, "ext": "png" });
        s.conn.lock().unwrap().execute("INSERT INTO media_sources (path, source) VALUES ('/c/matrix-media/old', ?1)", rusqlite::params![key("OLDKEYOLDKEY").to_string()]).unwrap();
        s.record_media_source("/c/matrix-media/new", &key("NEWKEYNEWKEY"), "matrix:@a:example.org").unwrap();
        assert_eq!(s.media_source("/c/matrix-media/new").unwrap(), Some(key("NEWKEYNEWKEY")));
        assert!(!on_disk(&dir, "NEWKEYNEWKEY"));
        assert_eq!(s.media_source("/c/matrix-media/old").unwrap(), Some(key("OLDKEYOLDKEY")), "an update changes nothing");

        // Drawn again, it is sealed, and housekeeping takes the last of the old text away.
        s.record_media_source("/c/matrix-media/old", &key("OLDKEYOLDKEY"), "matrix:@a:example.org").unwrap();
        s.incremental_vacuum().unwrap();
        assert!(!on_disk(&dir, "OLDKEYOLDKEY"));
        assert_eq!(s.media_source("/c/matrix-media/old").unwrap(), Some(key("OLDKEYOLDKEY")));

        // One row's key does not open in another's place.
        s.conn.lock().unwrap().execute("UPDATE media_sources SET source = (SELECT source FROM media_sources WHERE path LIKE '%new') WHERE path LIKE '%old'", []).unwrap();
        assert!(s.media_source("/c/matrix-media/old").is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn media_keys_go_with_the_history_and_with_the_account() {
        let (s, dir) = store();
        let put_old = |path: &str, source: &str| s.conn.lock().unwrap().execute("INSERT INTO media_sources (path, source) VALUES (?1, ?2)", rusqlite::params![path, source]).unwrap();
        let known = |path: &str| s.media_source(path).unwrap().is_some();
        let (a, b) = ("matrix:@a:example.org", "matrix:@b:example.org");
        s.record_media_source("/c/matrix-media/a", &serde_json::json!({ "file": { "k": 1 } }), a).unwrap();
        s.record_media_source("/c/matrix-media/both", &serde_json::json!({ "file": { "k": 1 } }), a).unwrap();
        s.record_media_source("/c/matrix-media/both", &serde_json::json!({ "file": { "k": 1 } }), b).unwrap();
        put_old("/c/matrix-media/old", r#"{"file":{"k":"OLDKEYOLDKEY"}}"#);
        put_old("/c/slack-media/old", r#"{"url":"https://files.example.org/x","account":"slack:1"}"#);
        put_old("/c/slack-avatars/odd", "not json");

        s.forget_account("slack:1").unwrap();
        assert!(!known("/c/slack-media/old") && known("/c/matrix-media/old") && known("/c/matrix-media/a"));
        s.forget_account(a).unwrap();
        assert!(!known("/c/matrix-media/a") && !known("/c/matrix-media/old"));
        assert!(known("/c/matrix-media/both"), "the other account has it too");
        assert!(!on_disk(&dir, "OLDKEYOLDKEY"));

        s.record_media_source("/c/stoat-avatars/x", &serde_json::json!({ "url": "https://example.org/x" }), "stoat:1").unwrap();
        s.clear_history(&[std::path::PathBuf::from("/c/stoat-avatars")]).unwrap();
        assert!(!known("/c/matrix-media/both") && known("/c/stoat-avatars/x"), "an avatar is not history");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn messages_due_to_expire_are_found_by_account_and_forgotten_when_gone() {
        let (s, dir) = store();
        s.note_expiry("googlechat:1|Team", "a", 100).unwrap();
        s.note_expiry("googlechat:1|Team", "b", 300).unwrap();
        s.note_expiry("googlechat:2|Other", "c", 50).unwrap();
        // Noting again moves the time rather than adding a second row.
        s.note_expiry("googlechat:1|Team", "a", 150).unwrap();
        assert!(s.expired_messages("googlechat:1|", 120).unwrap().is_empty());
        assert_eq!(s.expired_messages("googlechat:1|", 200).unwrap(), vec![("googlechat:1|Team".to_string(), "a".to_string())]);
        // A deleted message takes its expiry with it; so does a forgotten account.
        s.delete_message("googlechat:1|Team", "a").unwrap();
        assert!(s.expired_messages("googlechat:1|", 200).unwrap().is_empty());
        s.forget_account("googlechat:2").unwrap();
        assert!(s.expired_messages("googlechat:2|", 1000).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn append(s: &Store, buffer: &str, id: &str) {
        s.append_message(buffer, id, "someone", "hi", 1, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .expect("appending");
    }

    #[test]
    fn an_own_message_moves_on_through_sent_delivered_and_read_and_never_back() {
        let (s, dir) = store();
        s.append_message("b", "mine", "me", "hi", 1, false, false, "chat", None, &[], true, None, &[], &[], None, None, "dm", None, &[]).unwrap();
        append(&s, "b", "theirs");
        assert!(s.set_delivery("b", "mine", "sent").unwrap());
        assert!(s.set_delivery("b", "mine", "read").unwrap());
        assert!(!s.set_delivery("b", "mine", "delivered").unwrap(), "a late delivery does not undo a read");
        assert_eq!(s.get_message("b", "mine").unwrap().unwrap().delivery.as_deref(), Some("read"));
        assert!(!s.set_delivery("b", "theirs", "sent").unwrap(), "only the account's own messages");
        assert!(!s.set_delivery("b", "mine", "lost").unwrap(), "not a state");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_edit_keeps_what_the_message_said_before() {
        let (s, dir) = store();
        append(&s, "b", "m1");
        assert!(s.update_message_body("b", "m1", "second", &[], &[]).unwrap());
        assert!(s.update_message_body("b", "m1", "second", &[], &[]).unwrap(), "the same again");
        assert!(s.update_message_body("b", "m1", "third", &[], &[]).unwrap());
        let history = s.edit_history("b", "m1").unwrap();
        assert_eq!(history.iter().map(|(b, _)| b.as_str()).collect::<Vec<_>>(), vec!["hi", "second"]);
        assert!(s.edit_history("b", "nope").unwrap().is_empty());
        // Deleted, its earlier words are gone too.
        s.delete_message("b", "m1").unwrap();
        assert!(s.edit_history("b", "m1").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_edit_is_stamped_with_when_it_was_seen() {
        let (s, dir) = store();
        append(&s, "b", "m1");
        let before = s.get_message("b", "m1").unwrap().unwrap();
        assert!(!before.edited && before.edited_ts.is_none());
        assert!(s.update_message_body("b", "m1", "hi again", &[], &[]).unwrap());
        let after = s.get_message("b", "m1").unwrap().unwrap();
        assert!(after.edited);
        let at = after.edited_ts.expect("the time it was edited");
        assert!((chrono::Utc::now().timestamp() - at).abs() < 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The mode is a property of the file, so an existing scrollback.db -
    /// written months ago in rollback mode - has to be converted the first
    /// time this opens it, not only new ones created in WAL. Both halves are
    /// checked here: a fresh database, and one deliberately put back the old
    /// way and reopened.
    #[test]
    fn the_scrollback_db_is_in_wal_mode() {
        let (s, dir) = store();
        let journal_mode = |s: &Store| -> String {
            s.conn
                .lock()
                .unwrap()
                .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                .expect("asking the journal mode")
                .to_ascii_lowercase()
        };

        // One written the way it was before this change, then reopened.
        let old_path = dir.join("existing.db");
        let _ = std::fs::remove_file(&old_path);
        {
            let old = Store::open(&old_path).expect("opening store");
            old.conn
                .lock()
                .unwrap()
                .execute_batch("PRAGMA journal_mode = DELETE;")
                .expect("back to the old journal");
            assert_eq!(journal_mode(&old), "delete", "the fixture is not in the old mode");
        }
        let reopened = Store::open(&old_path).expect("reopening store");
        assert_eq!(journal_mode(&reopened), "wal", "an existing db was left in rollback mode");

        assert_eq!(journal_mode(&s), "wal", "a fresh db was not created in WAL mode");

        // Both, and in that order. SQLite refuses to set auto_vacuum on a
        // database already in WAL mode and does not say so, so getting these
        // two the wrong way round silently costs the ability to hand pages
        // back at all - which is what incremental_vacuum exists to do.
        let auto_vacuum: i64 = s
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .expect("asking auto_vacuum");
        assert_eq!(auto_vacuum, 2, "2 is INCREMENTAL; 0 means the vacuum can never reclaim anything");

        // And the fsync-per-message setting that is the other half of it.
        let sync: i64 = s
            .conn
            .lock()
            .unwrap()
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .expect("asking synchronous");
        assert_eq!(sync, 1, "1 is NORMAL; 2 is the FULL this was costing 26ms a message");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the journal mode is actually worth, measured through this file's
    /// own write path rather than a synthetic one.
    ///
    /// Ignored by default: it writes a few hundred rows twice and times them,
    /// so it is slow by design and its numbers depend on the disk underneath.
    /// Run it when changing anything about how this opens or writes:
    ///   cargo test --release -- --ignored wal_is_worth
    #[test]
    #[ignore]
    fn wal_is_worth_having() {
        // Not the temp dir: /tmp is tmpfs on most machines, where fsync costs
        // nothing and both settings measure the same. The database this is
        // about lives in the config directory, on a real filesystem, which is
        // where the difference is.
        let dir = dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(".cache")
            .join(format!("nobilis-wal-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wal = Store::open(&dir.join("wal.db")).expect("opening store");
        // The same store, opened the way it used to be.
        let old_path = dir.join("rollback.db");
        let _ = std::fs::remove_file(&old_path);
        let old = Store::open(&old_path).expect("opening store");
        old.conn.lock().unwrap().execute_batch(
            "PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;"
        ).expect("back to the old settings");

        let time = |s: &Store, tag: &str| {
            let start = std::time::Instant::now();
            for i in 0..300 {
                append(s, "#chan", &format!("{tag}-{i}"));
            }
            start.elapsed().as_secs_f64() * 1000.0 / 300.0
        };
        let before = time(&old, "old");
        let after = time(&wal, "new");
        println!("rollback+FULL {before:.2}ms per message, WAL+NORMAL {after:.2}ms per message");
        assert!(after < before, "WAL was not faster: {after:.2}ms against {before:.2}ms");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The vacuum used to hand back a flat 200 pages a pass, which against a
    /// real scrollback's ten thousand free ones was twelve days of catching up
    /// while more arrived. It has to clear what is actually free.
    #[test]
    fn the_vacuum_clears_the_freelist_rather_than_a_fixed_slice() {
        let (s, dir) = store();
        // Enough rows that deleting them frees well over the old 200 pages.
        for i in 0..4000 {
            append_saying(&s, "#chan", &format!("m{i}"), &"x".repeat(400));
        }
        s.prune_old_messages(10).expect("pruning");

        let free = |s: &Store| -> i64 {
            s.conn
                .lock()
                .unwrap()
                .query_row("PRAGMA freelist_count", [], |row| row.get(0))
                .expect("asking the freelist")
        };
        let before = free(&s);
        assert!(before > 200, "the fixture freed only {before} pages - it cannot show the difference");

        let reclaimed = s.incremental_vacuum().expect("vacuuming");
        let after = free(&s);
        assert!(
            reclaimed as i64 >= before - 256,
            "handed back {reclaimed} of {before} free pages"
        );
        assert!(after <= 256, "{after} pages still free after a vacuum");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An account that is removed has to take its messages with it: left
    /// behind, they reappear under an account added with the same id, as
    /// somebody else's conversation.
    #[test]
    fn forgetting_an_account_takes_its_messages_and_nobody_elses() {
        let (s, dir) = store();
        append(&s, "matrix:@a:server|!room", "m1");
        append(&s, "matrix:@a:server|!other", "m2");
        // A second account whose id begins with the first one's, which is the
        // case a naive prefix match gets wrong.
        append(&s, "matrix:@a:server.uk|!room", "m3");
        append(&s, "irc:libera|#chat", "m4");

        let gone = s.forget_account("matrix:@a:server").expect("forgetting");
        assert_eq!(gone, 2, "should have taken exactly its own two");

        let left = |buffer: &str| s.get_backlog(buffer, 0, 50).expect("backlog").len();
        assert_eq!(left("matrix:@a:server|!room"), 0);
        assert_eq!(left("matrix:@a:server|!other"), 0);
        assert_eq!(left("matrix:@a:server.uk|!room"), 1, "a different account was emptied");
        assert_eq!(left("irc:libera|#chat"), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Like `append`, but with text worth searching for.
    fn append_saying(s: &Store, buffer: &str, id: &str, body: &str) {
        s.append_message(buffer, id, "someone", body, 1, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .expect("appending");
    }

    /// The bug this table exists for: an initial sync replays the recent
    /// timeline, so the same reaction event arrives again on every reconnect.
    /// Counted by arithmetic that was one message reaching 33,224.
    #[test]
    fn the_same_reaction_event_is_only_counted_once() {
        let (s, _dir) = store();
        append(&s, "matrix:me|Room", "$msg1");

        let first = s.matrix_reaction_add("$rx1", "matrix:me|Room", "$msg1", "🙏", false).unwrap();
        assert_eq!(first.expect("a new reaction is news")[0].count, 1);

        // The same event, ten more times, as a flapping homeserver would.
        for _ in 0..10 {
            assert!(
                s.matrix_reaction_add("$rx1", "matrix:me|Room", "$msg1", "🙏", false).unwrap().is_none(),
                "a reaction already counted is not news, and must not be re-counted"
            );
        }

        let again = s.matrix_reaction_add("$rx2", "matrix:me|Room", "$msg1", "🙏", false).unwrap();
        assert_eq!(again.expect("a different event is a different reaction")[0].count, 2);
    }

    #[test]
    fn a_redacted_reaction_stops_being_counted() {
        let (s, _dir) = store();
        append(&s, "matrix:me|Room", "$msg1");
        s.matrix_reaction_add("$rx1", "matrix:me|Room", "$msg1", "🔥", false).unwrap();
        s.matrix_reaction_add("$rx2", "matrix:me|Room", "$msg1", "🔥", false).unwrap();

        let (buffer, msg, left) = s.matrix_reaction_remove("$rx1").unwrap().expect("that was a reaction");
        assert_eq!((buffer.as_str(), msg.as_str()), ("matrix:me|Room", "$msg1"));
        assert_eq!(left[0].count, 1);

        // The last one leaves no entry at all rather than a zero.
        let (_, _, none_left) = s.matrix_reaction_remove("$rx2").unwrap().expect("that was a reaction");
        assert!(none_left.is_empty());

        // Something that was never a reaction is not one now - which is how
        // the caller tells a reaction redaction from a message deletion.
        assert!(s.matrix_reaction_remove("$neverseen").unwrap().is_none());
    }

    #[test]
    fn my_own_reaction_is_marked_as_mine_among_others() {
        let (s, _dir) = store();
        append(&s, "matrix:me|Room", "$msg1");
        s.matrix_reaction_add("$rx1", "matrix:me|Room", "$msg1", "👍", false).unwrap();
        let with_mine = s.matrix_reaction_add("$rx2", "matrix:me|Room", "$msg1", "👍", true).unwrap().unwrap();
        assert_eq!(with_mine[0].count, 2);
        assert!(with_mine[0].me, "one of these is mine");

        // And stops being mine when mine is the one redacted.
        let (_, _, left) = s.matrix_reaction_remove("$rx2").unwrap().unwrap();
        assert_eq!(left[0].count, 1);
        assert!(!left[0].me);
    }

    #[test]
    fn reactions_are_counted_per_message_and_per_emoji() {
        let (s, _dir) = store();
        append(&s, "matrix:me|Room", "$msg1");
        append(&s, "matrix:me|Room", "$msg2");
        s.matrix_reaction_add("$a", "matrix:me|Room", "$msg1", "🙏", false).unwrap();
        s.matrix_reaction_add("$b", "matrix:me|Room", "$msg1", "😂", false).unwrap();
        let other = s.matrix_reaction_add("$c", "matrix:me|Room", "$msg2", "🙏", false).unwrap().unwrap();

        assert_eq!(other.len(), 1, "another message's reactions are its own");
        assert_eq!(other[0].count, 1);

        let first = s.get_message("matrix:me|Room", "$msg1").unwrap().expect("message is there");
        assert_eq!(first.reactions.len(), 2);
        assert!(first.reactions.iter().all(|r| r.count == 1));
    }

    fn mention(s: &Store, buffer: &str, id: &str, kind: &str) {
        s.append_message(buffer, id, "someone", "hey you", 1, false, true, "chat", None, &[], false, None, &[], &[], None, None, kind, None, &[])
            .expect("appending");
    }

    /// Like `append`, but at a time - so "newest" can be checked.
    fn append_at(s: &Store, buffer: &str, id: &str, ts: i64) {
        s.append_message(buffer, id, "someone", "hi", ts, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .expect("appending");
    }

    /// Like `append_at`, but the account's own.
    fn append_own_at(s: &Store, buffer: &str, id: &str, ts: i64) {
        s.append_message(buffer, id, "me", "hi", ts, false, false, "chat", None, &[], true, None, &[], &[], None, None, "channel", None, &[])
            .expect("appending");
    }

    #[test]
    fn finds_the_newest_message_and_whether_it_is_the_accounts_own() {
        let (s, _dir) = store();
        assert_eq!(s.newest_msg("b").unwrap(), None);
        append_at(&s, "b", "m1", 100);
        assert_eq!(s.newest_msg("b").unwrap(), Some(("m1".to_string(), false)));
        append_own_at(&s, "b", "m2", 200);
        assert_eq!(s.newest_msg("b").unwrap(), Some(("m2".to_string(), true)));
        append_at(&s, "b", "m3", 300);
        assert_eq!(s.newest_msg("b").unwrap(), Some(("m3".to_string(), false)));
    }

    #[test]
    fn finds_what_the_account_has_said_in_a_set_of_rooms_since_a_time() {
        let (s, _dir) = store();
        let rooms = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(s.own_message_ids_since(&[], 0, 5).unwrap().is_empty(), "no rooms is no message");
        append_at(&s, "a", "m1", 500);
        assert!(s.own_message_ids_since(&rooms(&["a"]), 0, 5).unwrap().is_empty(), "somebody else's message is not the account's");
        append_own_at(&s, "b", "m2", 100);
        append_own_at(&s, "b", "m3", 200);
        assert_eq!(s.own_message_ids_since(&rooms(&["a", "b"]), 0, 5).unwrap(), vec!["m3", "m2"], "newest first");
        assert!(s.own_message_ids_since(&rooms(&["a"]), 0, 5).unwrap().is_empty(), "in another room");
        assert!(s.own_message_ids_since(&rooms(&["b"]), 201, 5).unwrap().is_empty(), "before the account joined");
        assert_eq!(s.own_message_ids_since(&rooms(&["b"]), 0, 1).unwrap(), vec!["m3"], "no more than asked for");
        // More rooms than one query holds.
        let many: Vec<String> = (0..450).map(|i| format!("r{i}")).chain(std::iter::once("b".to_string())).collect();
        assert_eq!(s.own_message_ids_since(&many, 0, 5).unwrap().len(), 2);
    }

    #[test]
    fn finds_the_newest_message_to_mark_a_room_read_up_to() {
        let (s, _dir) = store();
        assert_eq!(s.newest_message_id("b").unwrap(), None, "an empty room has nothing to have read");

        append_at(&s, "b", "$one", 100);
        append_at(&s, "b", "$two", 300);
        append_at(&s, "b", "$mid", 200);
        // Newest by time, not by arrival: history arriving after a live
        // message must not move the marker backwards.
        assert_eq!(s.newest_message_id("b").unwrap().as_deref(), Some("$two"));
        // And it is that room's newest, not the store's.
        append_at(&s, "other", "$elsewhere", 999);
        assert_eq!(s.newest_message_id("b").unwrap().as_deref(), Some("$two"));
    }

    #[test]
    fn a_mention_is_found_without_the_conversation_being_open() {
        // The whole point: buffers live only as long as the daemon, so a
        // mention that could only be found by naming a live one disappeared
        // over a restart even though it was on disk the whole time.
        let (st, dir) = store();
        mention(&st, "irc|#chan", "1", "channel");

        let found = st.mentions(&[], 50).unwrap();
        assert_eq!(found.len(), 1, "a mention must not need its channel to be open");
        assert_eq!(found[0].buffer_id, "irc|#chan");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_direct_message_is_not_a_mention() {
        // It already has its own conversation and its own row in the list;
        // collecting it here would also drag in every service robot that says
        // your name in a query.
        let (st, dir) = store();
        mention(&st, "irc|NickServ", "1", "dm");
        assert!(st.mentions(&[], 50).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_mention_written_before_this_change_still_needs_its_channel_named() {
        // Rows from before messages recorded which kind of conversation they
        // were in have nothing to vouch for them but the live buffer list,
        // which is exactly what this used to rely on.
        let (st, dir) = store();
        st.append_message("irc|#old", "1", "someone", "hey you", 1, false, true, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .unwrap();
        st.conn.lock().unwrap().execute("UPDATE messages SET buffer_kind = NULL", []).unwrap();

        assert!(st.mentions(&[], 50).unwrap().is_empty(), "nothing vouches for it");
        assert_eq!(st.mentions(&["irc|#old".to_string()], 50).unwrap().len(), 1, "the live list still does");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_transfer_is_remembered_and_updated_in_place() {
        let (st, dir) = store();
        let mut row = super::TransferRow {
            id: "t1".into(),
            account_id: "irc|a".into(),
            outgoing: false,
            peer: "someone".into(),
            file_name: "film.mkv".into(),
            raw_name: "film.mkv".into(),
            size: 100,
            received: 0,
            state: "receiving".into(),
            path: None,
            error: None,
            ts: 42,
                    kind: "dcc".to_string(),
        };
        st.record_transfer(&row).unwrap();
        row.received = 100;
        row.state = "done".into();
        row.path = Some("/tmp/film.mkv".into());
        st.record_transfer(&row).unwrap();

        let back = st.recent_transfers(50).unwrap();
        assert_eq!(back.len(), 1, "the same transfer must not become two");
        assert_eq!(back[0].state, "done");
        assert_eq!(back[0].received, 100);
        assert_eq!(back[0].path.as_deref(), Some("/tmp/film.mkv"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_message_stored_twice_is_only_new_once() {
        // What a reconnect looks like: the backend replays a room's recent
        // history, and every message in it arrives again. Saying so is what
        // stops a mention in that history notifying on every reconnect - the
        // same one, over and over, for a message read hours ago.
        let (st, dir) = store();
        let first = st
            .append_message("room", "uuid-1", "someone", "hi", 1, false, true, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .expect("appending");
        let again = st
            .append_message("room", "uuid-1", "someone", "hi", 1, false, true, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .expect("appending again");

        assert!(first, "the first time is new");
        assert!(!again, "the second time is a replay, not a message");
        assert_eq!(st.get_backlog("room", i64::MAX, 50).unwrap().len(), 1, "and only one was kept");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_same_id_in_two_rooms_is_two_messages() {
        // The index is on the pair, not the id: a whisper and a room message
        // can carry the same uuid, and treating the second as a replay would
        // silently drop it.
        let (st, dir) = store();
        assert!(st
            .append_message("room", "shared", "someone", "hi", 1, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .unwrap());
        assert!(st
            .append_message("Whispers", "shared", "someone", "hi", 1, false, false, "whisper", None, &[], false, None, &[], &[], None, None, "channel", None, &[])
            .unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn search_finds_a_fragment_and_stays_inside_its_buffer() {
        let (st, dir) = store();
        append_saying(&st, "a", "1", "just need to broil some broc");
        append_saying(&st, "a", "2", "unrelated chatter");
        append_saying(&st, "b", "3", "broil something else entirely");

        let hits = st.search_messages("a", "broil", 50).unwrap();
        assert_eq!(hits.len(), 1, "expected one hit, got {hits:?}");
        assert_eq!(hits[0].id, "1");

        // A search is for a fragment, not a whole word.
        assert_eq!(st.search_messages("a", "roil so", 50).unwrap().len(), 1);
        // And it must not reach into another conversation.
        assert_eq!(st.search_messages("b", "broil", 50).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_wildcard_in_the_query_is_not_a_wildcard() {
        // Searching for "50%" must not match every message starting "50".
        let (st, dir) = store();
        append_saying(&st, "a", "1", "down 50% this quarter");
        append_saying(&st, "a", "2", "50 people showed up");

        let hits = st.search_messages("a", "50%", 50).unwrap();
        assert_eq!(hits.len(), 1, "the percent sign was treated as a wildcard: {hits:?}");
        assert_eq!(hits[0].id, "1");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_swept_thumbnail_is_not_reported_as_still_being_there() {
        // The thumbnail cache is capped and sweeps its oldest files, while the
        // message that named one goes on naming it. A client told about a file
        // that is gone shows a broken picture and, worse, reports the link as
        // expired - when the link is fine and the local copy simply aged out.
        let dir = std::env::temp_dir().join(format!("nobilis-store-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let present = dir.join("kept");
        std::fs::write(&present, b"x").unwrap();

        let mut attachments = vec![
            Attachment {
                thumbnail_path: Some(format!("file://{}", present.display())),
                path: Some(format!("file://{}", dir.join("swept").display())),
                ..Default::default()
            },
            Attachment {
                thumbnail_path: Some(format!("file://{}", dir.join("also-swept").display())),
                ..Default::default()
            },
        ];
        drop_missing_local_copies(&mut attachments);

        assert!(attachments[0].thumbnail_path.is_some(), "a file that exists was dropped");
        assert!(attachments[0].path.is_none(), "a swept original was still advertised");
        assert!(attachments[1].thumbnail_path.is_none(), "a swept thumbnail was still advertised");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_telegram_file_not_fetched_yet_is_still_advertised() {
        // Its name is given when the message is recorded and the file is fetched when the window asks, so
        // "not there" is how it starts and not a sign it was swept.
        let mut attachments = vec![Attachment {
            path: Some("file:///home/someone/.cache/nobilis/telegram-media/tg_1_n1_2_full.jpg".to_string()),
            thumbnail_path: Some("file:///home/someone/.cache/nobilis/telegram-media/tg_1_n1_2_thumb.jpg".to_string()),
            ..Default::default()
        }];
        drop_missing_local_copies(&mut attachments);
        assert!(attachments[0].path.is_some() && attachments[0].thumbnail_path.is_some());
        let mut swept = vec![Attachment { path: Some("file:///home/someone/.cache/nobilis/matrix-media/gone.jpg".to_string()), ..Default::default() }];
        drop_missing_local_copies(&mut swept);
        assert!(swept[0].path.is_none(), "another service's swept file is still dropped");
    }

    #[test]
    fn a_remote_url_is_left_alone() {
        // Only local copies are checked; a https link is not this code's
        // business and must survive untouched.
        let mut attachments = vec![Attachment {
            url: Some("https://cdn.discordapp.com/attachments/1/2/a.png".to_string()),
            thumbnail_path: None,
            ..Default::default()
        }];
        drop_missing_local_copies(&mut attachments);
        assert_eq!(attachments[0].url.as_deref(), Some("https://cdn.discordapp.com/attachments/1/2/a.png"));
    }

    #[test]
    fn reports_only_the_ids_this_buffer_already_stores() {
        let (s, dir) = store();
        append(&s, "discord:a|#chan", "100");
        append(&s, "discord:a|#chan", "101");

        let known = s.existing_msg_ids("discord:a|#chan", &["100", "101", "102"]).unwrap();
        assert_eq!(known.len(), 2);
        assert!(known.contains("100") && known.contains("101"));
        // 102 is what a refill would go on to store.
        assert!(!known.contains("102"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn does_not_confuse_the_same_id_in_another_buffer() {
        // Discord snowflakes are unique, but IRC/Sneedchat ids are not
        // globally so - a refill keyed on id alone would skip storing a
        // message because some other buffer happens to hold that id.
        let (s, dir) = store();
        append(&s, "discord:a|#one", "100");

        assert!(s.existing_msg_ids("discord:a|#two", &["100"]).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_request_asks_the_database_nothing() {
        let (s, dir) = store();
        assert!(s.existing_msg_ids("discord:a|#chan", &[]).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod dedupe_tests {
    use super::*;

    fn store() -> Store {
        Store::open(std::path::Path::new(":memory:")).unwrap()
    }

    #[test]
    fn what_steam_people_were_called_is_kept_per_account_and_replaced_when_they_rename() {
        let s = store();
        assert!(s.steam_names("steam:a").unwrap().is_empty());
        s.remember_steam_names("steam:a", &[(7, "Gabe".into()), (8, "Alyx".into())]).unwrap();
        s.remember_steam_names("steam:b", &[(7, "Somebody else".into())]).unwrap();
        s.remember_steam_names("steam:a", &[(7, "Gabe N.".into())]).unwrap();
        let mut a = s.steam_names("steam:a").unwrap();
        a.sort();
        assert_eq!(a, vec![(7, "Gabe N.".to_string()), (8, "Alyx".to_string())]);
        assert_eq!(s.steam_names("steam:b").unwrap(), vec![(7, "Somebody else".to_string())]);
    }

    fn put(s: &Store, buffer: &str, id: &str, body: &str) {
        let _ = s.append_message(buffer, id, "nick", body, 1, false, false, "chat", None, &[], false, None, &[], &[], None, None, "channel", None, &[]);
    }

    /// A backend replaying history it already has - Sneedchat does this on
    /// every reconnect - must not stack up copies. Seven of them is what made
    /// a frontend's keyed rows collide.
    #[test]
    fn recording_the_same_message_twice_stores_it_once() {
        let s = store();
        for _ in 0..7 {
            put(&s, "acct|#room", "abc", "hello");
        }
        assert_eq!(s.get_backlog("acct|#room", 0, 100).unwrap().len(), 1);
    }

    /// The first copy wins, so a replay cannot rewrite what was said.
    #[test]
    fn a_replay_does_not_overwrite_the_stored_copy() {
        let s = store();
        put(&s, "acct|#room", "abc", "what was said");
        put(&s, "acct|#room", "abc", "something else");
        let rows = s.get_backlog("acct|#room", 0, 100).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].body, "what was said");
    }

    /// Two conversations can hold the same id without either shadowing the
    /// other - a bridged message legitimately exists in both.
    #[test]
    fn the_same_id_in_two_buffers_is_two_messages() {
        let s = store();
        put(&s, "acct|#one", "abc", "hello");
        put(&s, "acct|#two", "abc", "hello");
        assert_eq!(s.get_backlog("acct|#one", 0, 100).unwrap().len(), 1);
        assert_eq!(s.get_backlog("acct|#two", 0, 100).unwrap().len(), 1);
    }

    /// The daemon's own cached-picture links leave the text and become
    /// attachments; a `file://` somebody typed stays as text.
    #[test]
    fn cached_links_move_and_typed_ones_stay() {
        let body = "look [img]file:///home/a/.cache/nobilis/sneedchat-attachments/9623396.jpeg[/img] and file:///etc/passwd";
        let (text, found) = cached_links_in(body);
        assert_eq!(text, "look  and file:///etc/passwd");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, "image");
        assert_eq!(found[0].filename.as_deref(), Some("9623396.jpeg"));
        assert_eq!(found[0].path.as_deref(), Some("file:///home/a/.cache/nobilis/sneedchat-attachments/9623396.jpeg"));

        let (same, none) = cached_links_in("nothing cached here");
        assert_eq!(same, "nothing cached here");
        assert!(none.is_empty());
    }

    /// What the window showed is read back as it was written, and a second
    /// save replaces the first rather than adding to it.
    #[test]
    fn the_layout_reads_back_and_is_replaced_whole() {
        let s = store();
        let buffer: crate::model::Buffer = serde_json::from_value(serde_json::json!({
            "id": "acct|#one", "accountId": "acct", "kind": "channel", "name": "#one",
            "groupId": "account:acct", "category": "Text", "position": 3
        }))
        .unwrap();
        let group: crate::model::BufferGroup = serde_json::from_value(serde_json::json!({
            "id": "acct|guild:1", "accountId": "acct", "service": "discord", "kind": "guild", "name": "A server"
        }))
        .unwrap();
        s.save_layout(std::slice::from_ref(&buffer), std::slice::from_ref(&group)).unwrap();
        let (buffers, groups) = s.load_layout().unwrap();
        assert_eq!(buffers.len(), 1);
        assert_eq!(buffers[0].id, "acct|#one");
        assert_eq!(buffers[0].category.as_deref(), Some("Text"));
        assert_eq!(buffers[0].position, 3);
        assert_eq!(groups, vec![group]);

        s.save_layout(&[], &[]).unwrap();
        let (buffers, groups) = s.load_layout().unwrap();
        assert!(buffers.is_empty() && groups.is_empty());

        let folder = serde_json::json!({ "id": "acct|folder:5", "name": "Games", "members": ["acct|guild:1"] });
        s.save_folders(&[("acct".to_string(), vec![folder.clone()]), ("other".to_string(), vec![])].into()).unwrap();
        assert_eq!(s.load_folders().unwrap(), vec![("acct".to_string(), vec![folder])]);
        s.save_folders(&Default::default()).unwrap();
        assert!(s.load_folders().unwrap().is_empty());
    }
}
