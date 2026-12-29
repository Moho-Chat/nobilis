use super::wire::*;
use crate::accounts::IrcAccountConfig;
use crate::backend;
use crate::state::AppState;
use serde_json::Value;

/// One handler per JSON-RPC method (daemon/nobilis/api.c's handle_request,
/// split out of the socket-framing code). Returns (result, error) - exactly
/// one is Some, matching the wire contract's response shape.
/// An HTTP client and a token for a signed-in Kick account.
///
/// One place, because every moderation call needs both and the signed-out
/// case needs saying rather than reporting as "not connected" - the account
/// is connected and reading fine, it simply cannot act.
/// Which account a conversation belongs to, or an empty string - which every
/// lookup that takes one already treats as "no such account".
fn channel_account(state: &AppState, buffer_id: &str) -> String {
    state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default()
}

fn kick_credential(state: &AppState, account_id: &str) -> std::result::Result<(reqwest::Client, String), String> {
    let cfg = state.accounts.get_kick(account_id).ok_or_else(|| "no such account".to_string())?;
    let token = cfg
        .token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "sign in to Kick from Accounts to moderate".to_string())?;
    let http = backend::kick::api::client().map_err(|e| e.to_string())?;
    Ok((http, token))
}

/// Stops somebody's messages arriving, on whichever service they are on.
///
/// One place rather than two, because the menu entry and the typed command
/// are the same request. Answers with where the ignore holds: "account" when
/// the service itself was told and it follows the account everywhere, "window"
/// when there was nobody to tell and this is moho declining to show what still
/// arrives.
async fn apply_ignore(state: &AppState, account_id: &str, target: &str, ignored: bool) -> anyhow::Result<&'static str> {
    match crate::model::service_of(account_id) {
        // The homeserver keeps the list and stops sending the messages, so
        // there is nothing to keep here.
        "matrix" => {
            backend::matrix::set_ignored_user(state, account_id, target, ignored).await?;
            Ok("account")
        }
        // Discord has a real block. It is told as well as recorded, because a
        // block is account-wide and people expect it to hold in the phone app
        // too - and recorded as well as told, because the gateway keeps
        // delivering what a blocked person says and it is this client that
        // has to stop showing it.
        "discord" => {
            backend::discord::set_blocked(state, account_id, target, ignored).await?;
            state.ignores.set(account_id, target, ignored);
            Ok("account")
        }
        // Stoat has a real block too, told as well as recorded for the same reason: a blocked person's messages in a
        // server still arrive, and this client has to stop showing them.
        // XMPP keeps the list on the account (XEP-0191): told to the server, which stops delivering what they send.
        "xmpp" => {
            let handle = state.runtime.xmpp_handle(account_id).ok_or_else(|| anyhow::anyhow!("that XMPP account is not connected"))?;
            backend::xmpp::blocking::set(&handle, target, ignored).await.map_err(|e| anyhow::anyhow!(e))?;
            state.ignores.set(account_id, target, ignored);
            Ok("account")
        }
        "stoat" => {
            let handle = state.runtime.stoat_handle(account_id).ok_or_else(|| anyhow::anyhow!("that Stoat account is not connected"))?;
            backend::stoat::people::block(state, &handle, target, ignored).await?;
            state.ignores.set(account_id, target, ignored);
            Ok("account")
        }
        "fluxer" if target.parse::<u64>().is_ok() => {
            let handle = state.runtime.fluxer_handle(account_id).ok_or_else(|| anyhow::anyhow!("that Fluxer account is not connected"))?;
            backend::fluxer::people::block(state, &handle, target, ignored).await?;
            state.ignores.set(account_id, target, ignored);
            Ok("account")
        }
        // Telegram's block list is the account's, so it holds on the phone too; recorded here as well, because what a
        // blocked person says in a group still arrives. Only a person's number can be blocked: a name is only hidden.
        "telegram" if target.parse::<i64>().is_ok_and(|n| n > 0) => {
            backend::telegram::people::block(state, account_id, target, ignored).await.map_err(|e| anyhow::anyhow!(e))?;
            state.ignores.set(account_id, target, ignored);
            Ok("account")
        }
        "googlechat" if target.chars().all(|c| c.is_ascii_digit()) && !target.is_empty() => {
            let handle = state.runtime.googlechat_handle(account_id).ok_or_else(|| anyhow::anyhow!("that Google Chat account is not connected"))?;
            backend::googlechat::people::block_user(&handle, target, ignored, false).await.map_err(|e| anyhow::anyhow!(e))?;
            state.ignores.set(account_id, target, ignored);
            Ok("account")
        }
        _ => {
            state.ignores.set(account_id, target, ignored);
            Ok("window")
        }
    }
}

/// Reconnects an account from its stored settings, whatever its service.
fn respawn_account(state: &AppState, id: &str) {
    if id.starts_with("discord:") {
        if let Some(cfg) = state.accounts.get_discord(id) {
            backend::discord::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("sneedchat:") {
        if let Some(cfg) = state.accounts.get_sneedchat(id) {
            backend::sneedchat::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("matrix:") {
        if let Some(cfg) = state.accounts.get_matrix(id) {
            backend::matrix::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("kick:") {
        if let Some(cfg) = state.accounts.get_kick(id) {
            backend::kick::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("steam:") {
        if let Some(cfg) = state.accounts.get_steam(id) {
            backend::steam::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("twitch:") {
        if let Some(cfg) = state.accounts.get_twitch(id) {
            backend::twitch::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("xmpp:") {
        if let Some(cfg) = state.accounts.get_xmpp(id) {
            backend::xmpp::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("telegram:") {
        // Telegram and Stoat were missing here, so changing their route (or restarting Tor) left the old connection
        // running on the old path until the next restart.
        if let Some(cfg) = state.accounts.get_telegram(id) {
            backend::telegram::connect::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("stoat:") {
        if let Some(cfg) = state.accounts.get_stoat(id) {
            backend::stoat::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("fluxer:") {
        if let Some(cfg) = state.accounts.get_fluxer(id) {
            backend::fluxer::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("mattermost:") {
        if let Some(cfg) = state.accounts.get_mattermost(id) {
            backend::mattermost::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("slack:") {
        if let Some(cfg) = state.accounts.get_slack(id) {
            backend::slack::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("rocketchat:") {
        if let Some(cfg) = state.accounts.get_rocketchat(id) {
            backend::rocketchat::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("googlechat:") {
        if let Some(cfg) = state.accounts.get_googlechat(id) {
            backend::googlechat::spawn(state.clone(), cfg);
        }
    } else if id.starts_with("signal:") {
        // Its route is read when it connects: a change applies by connecting again (seen on the first real account,
        // where an account set to strict Tor stayed on its direct connection).
        if let Some(cfg) = state.accounts.get_signal(id) {
            backend::signal::spawn(state.clone(), cfg);
        }
    } else if let Some(cfg) = state.accounts.get_irc(id) {
        backend::irc::spawn(state.clone(), cfg);
    }
}

/// Reconnects every connected account that goes through Tor or the proxy -
/// after Tor itself was restarted, which leaves their connections on circuits
/// that are gone.
fn reconnect_routed(state: &AppState) {
    let router = crate::net::route::router();
    for account in state.runtime.list_accounts(state) {
        if account.state != "disconnected" && (account.use_tor || router.tunnel_all()) {
            respawn_account(state, &account.id);
        }
    }
}

/// Captures a per-sign-in routing choice from the request's `useTor` flag and
/// any existing account's stored route (which is never lowered), then ensures
/// Tor or the proxy is ready before any network work begins.
async fn capture_sign_in_route(
    state: &AppState,
    service: &str,
    params: &Value,
    existing_account_id: Option<&str>,
) -> Result<crate::net::route::SignInRoute, String> {
    let requested = p_bool(params, "useTor", false);
    let existing = existing_account_id.is_some_and(|id| state.accounts.is_routed(id))
        || p_str_opt(params, "accountId").is_some_and(|id| state.accounts.is_routed(id));
    let route = crate::net::route::SignInRoute::capture(service, requested, existing);
    if let Err(e) = route.prepare(|_| {}).await {
        return Err(format!("couldn't start Tor or reach the proxy: {e:#}"));
    }
    Ok(route)
}

pub async fn dispatch(
    state: &AppState,
    method: &str,
    params: &Value,
    subscriptions: &super::Subscriptions,
) -> (Option<Value>, Option<String>) {
    dispatch_for_client(state, 0, method, params, subscriptions).await
}

pub async fn dispatch_for_client(
    state: &AppState,
    client_id: u64,
    method: &str,
    params: &Value,
    subscriptions: &super::Subscriptions,
) -> (Option<Value>, Option<String>) {
    match method {
        "listAccounts" => (Some(serde_json::to_value(state.runtime.list_accounts(state)).unwrap()), None),

        "listBuffers" => (Some(serde_json::to_value(state.runtime.list_buffers()).unwrap()), None),

        // The rail: whatever the backends registered (Discord guilds today,
        // Matrix spaces later), plus an entry for every account whose protocol
        // has no grouping of its own. Synthesised here rather than registered
        // per-backend so IRC and Sneedchat need no code to appear at all.
        "listBufferGroups" => {
            let mut groups = state.runtime.list_buffer_groups();
            let registered: std::collections::HashSet<String> = groups.iter().map(|g| g.id.clone()).collect();
            for account in state.runtime.list_accounts(state) {
                if registered.contains(&crate::model::account_group_id(&account.id)) {
                    continue;
                }
                groups.push(account_group(&account));
            }
            groups.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.name.cmp(&b.name)));
            (Some(serde_json::to_value(groups).unwrap()), None)
        }

        // Whatever this conversation lets you put in a message that is not
        // text. Two services answer it and they answer differently - Discord's
        // emoji carry their picture in the token, while Kick's have to be
        // named alongside a URL and a verdict on whether this account may send
        // them - but the question the client is asking is the same one, so it
        // stays one method rather than becoming one per protocol.
        // Everything this account can send, wherever it came from.
        //
        // A different question from `listBufferEmoji`, which answers "what
        // does this room own" and is what rendering a message needs. This is
        // what the picker needs, and on every service moho speaks the two
        // differ: Discord Nitro reaches every guild's emoji from anywhere, a
        // Kick subscription reaches that channel's emotes across the site.
        //
        // `bufferId` is where the answer is *for* - each source comes back
        // saying whether it can be sent there - rather than what limits it.
        "listAllEmoji" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listAllEmoji requires \"bufferId\"".to_string()));
            };
            let account_id = channel_account(state, buffer_id);
            if account_id.starts_with("steam:") {
                backend::steam::emoticons::refresh(state, &account_id).await;
            }
            // Twitch's: what the account can use in a channel changes under it (a reward unlocks one, a 24-hour
            // unlock lapses), so the picker reads it again when what it holds is a couple of minutes old.
            if account_id.starts_with("twitch:") {
                if let Some(buffer) = state.runtime.get_buffer(buffer_id) {
                    if let (Some(room), true) = backend::twitch::emotes::user_emotes_state(&buffer.account_id, &buffer.name, std::time::Duration::from_secs(120)) {
                        backend::twitch::connect::refresh_user_emotes(state, &buffer.account_id, &buffer.name, &room).await;
                    }
                }
            }
            let mut sources = state.runtime.emoji_catalogue(&account_id);
            // Steam's stickers are sent, not typed: they have their own tab, asked for
            // by `listSteamStickers`, and are not a section of emoji.
            sources.retain(|s| s.id != backend::steam::emoticons::STICKERS);

            // Sneedchat's table is the same everywhere and belongs to no
            // room, so it is added here rather than recorded per channel.
            if account_id.starts_with("sneedchat:") {
                sources.push(crate::model::EmojiSource {
                    id: "sneedchat".to_string(),
                    name: "Sneedchat".to_string(),
                    service: "sneedchat".to_string(),
                    kind: "text".to_string(),
                    icon_url: None,
                    buffers: Vec::new(),
                    sendable_anywhere: true,
                    // The chat's own list once a connection has read it; the
                    // bundled table until then.
                    emoji: backend::sneedchat::catalogue::picker_entries().unwrap_or_else(|| {
                        backend::sneedchat::smilies::SMILIES
                            .iter()
                            .map(|s| crate::model::EmojiEntry {
                                id: s.aliases.first().unwrap_or(&s.label).to_string(),
                                name: s.label.to_string(),
                                url: None,
                                animated: false,
                                locked: false,
                            })
                            .collect()
                    }),
                });
            }

            // Whether each source reaches this conversation. Worked out here
            // rather than stored, because it is a fact about the pair.
            // A Twitch channel's section is marked by the channel's own picture, which is known to the
            // conversation and not to the source.
            let channel_picture = state.runtime.get_buffer(buffer_id).filter(|_| account_id.starts_with("twitch:")).and_then(|b| b.avatar_url.map(|a| (format!("twitch:{}", b.name), a)));
            let answer: Vec<serde_json::Value> = sources
                .into_iter()
                .map(|mut s| {
                    if s.icon_url.is_none() {
                        if let Some((id, picture)) = &channel_picture {
                            if s.id == *id {
                                s.icon_url = Some(picture.clone());
                            }
                        }
                    }
                    let here = s.buffers.is_empty() || s.buffers.iter().any(|b| b == buffer_id);
                    let usable = here || s.sendable_anywhere;
                    let mut v = serde_json::to_value(&s).unwrap_or_default();
                    v["usableHere"] = serde_json::json!(usable);
                    v
                })
                .collect();
            (Some(serde_json::json!(answer)), None)
        }

        // The stickers a Steam account has - all it can send, and the only ones the
        // picker offers.
        "listSteamStickers" => match p_str_opt(params, "bufferId") {
            None => (None, Some("listSteamStickers requires \"bufferId\"".to_string())),
            Some(buffer_id) => {
                let account_id = channel_account(state, buffer_id);
                // What the account has can have changed since it signed in.
                backend::steam::emoticons::refresh(state, &account_id).await;
                let stickers: Vec<serde_json::Value> = state
                    .runtime
                    .emoji_catalogue(&account_id)
                    .into_iter()
                    .filter(|s| s.id == backend::steam::emoticons::STICKERS)
                    .flat_map(|s| s.emoji)
                    .map(|e| serde_json::json!({ "name": e.name, "pack": "Steam", "body": e.name, "id": e.id, "url": e.url }))
                    .collect();
                (Some(serde_json::json!(stickers)), None)
            }
        },

        // A sticker is a message: Steam's client sends the command and Steam turns it into the picture.
        "sendSteamSticker" => {
            let (Some(buffer), Some(name)) = (p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)), p_str_opt(params, "name")) else {
                return (None, Some("sendSteamSticker requires a known \"bufferId\" and a \"name\"".to_string()));
            };
            if !backend::steam::emoticons::is_owned_sticker(state, &buffer.account_id, name) {
                return (None, Some("this account does not have that sticker".to_string()));
            }
            match backend::steam::send_message(state, &buffer, &format!("/sticker {name}")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "listBufferEmoji" => match p_str_opt(params, "bufferId") {
            None => (None, Some("listBufferEmoji requires \"bufferId\"".to_string())),
            Some(buffer_id) if buffer_id.starts_with("kick:") => match state.runtime.kick_channel(buffer_id) {
                None => (Some(serde_json::json!([])), None),
                Some(channel) => (
                    Some(serde_json::json!(backend::kick::emotes::offer(&channel.emotes, channel.subscribed))),
                    None,
                ),
            },
            // Twitch's: what the account can use there, and the other services'.
            Some(buffer_id) if buffer_id.starts_with("twitch:") => {
                let Some(buffer) = state.runtime.get_buffer(buffer_id) else { return (Some(serde_json::json!([])), None) };
                // What this account can use there changes under it (a 24-hour unlock lapses, a reward unlocks one):
                // read again when the picker asks and what it was told is a couple of minutes old.
                if let (Some(room), true) = backend::twitch::emotes::user_emotes_state(&buffer.account_id, &buffer.name, std::time::Duration::from_secs(120)) {
                    backend::twitch::connect::refresh_user_emotes(state, &buffer.account_id, &buffer.name, &room).await;
                }
                let mut sources = state.runtime.emoji_catalogue(&buffer.account_id);
                sources.retain(|s| s.buffers.iter().any(|b| b == buffer_id));
                let mut seen = std::collections::HashSet::new();
                let emoji: Vec<serde_json::Value> = sources
                    .into_iter()
                    .flat_map(|s| s.emoji)
                    .filter(|e| !e.locked && seen.insert(e.name.clone()))
                    .map(|e| serde_json::json!({ "id": e.id, "name": e.name, "animated": e.animated, "url": e.url, "locked": false }))
                    .collect();
                (Some(serde_json::json!(emoji)), None)
            }
            // Steam's emoticons are the account's, the same in every conversation.
            Some(buffer_id) if buffer_id.starts_with("steam:") => {
                let emoji: Vec<serde_json::Value> = state
                    .runtime
                    .emoji_catalogue(&channel_account(state, buffer_id))
                    .into_iter()
                    .flat_map(|s| s.emoji)
                    .map(|e| serde_json::json!({ "id": e.id, "name": e.name, "animated": false, "url": e.url }))
                    .collect();
                (Some(serde_json::json!(emoji)), None)
            }
            Some(buffer_id) => (Some(serde_json::json!(state.runtime.get_discord_buffer_emojis(buffer_id))), None),
        },

        // Sneedchat's own site-wide smiley table (see backend/sneedchat/
        // smilies.rs) - unlike Discord's per-guild emoji above, this is
        // fixed and global, so no bufferId is needed. `file` is a filename
        // within the client's own bundled sneedchat-smilies/ resource dir,
        // not a URL - these images ship with the client rather than being
        // fetched from kiwifarms.st at runtime, so the client resolves the
        // actual path itself (it already knows its own install directory)
        // and this needs no I/O of any kind to answer.
        // Small local copies of Kick emotes, by id.
        //
        // Kick serves one size and it is 500x500 animated, which a 26-pixel
        // cell decodes in full - see backend/kick/emotecache. The client asks
        // for what it is about to draw and rewrites the URL, so the big
        // original is never requested at all once this has answered.
        //
        // No ids means "what have you got", which is how a client fills its
        // map at startup without asking for anything to be fetched.
        "kickEmotes" => {
            let ids: Vec<String> = params
                .get("ids")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            (Some(serde_json::json!(backend::kick::emotecache::resolve(&ids).await)), None)
        }

        // The chat's own emoticons, once a connection has read them, each
        // with its cached picture (`path`); until then the table that ships
        // with the client, whose `file` the client resolves itself.
        "listSneedchatSmilies" => (
            Some(serde_json::json!(backend::sneedchat::catalogue::smilies_json().unwrap_or_else(|| backend::sneedchat::smilies::SMILIES
                .iter()
                .map(|s| serde_json::json!({ "label": s.label, "aliases": s.aliases, "file": s.file }))
                .collect()))),
            None,
        ),

        // The reactions the chat offers, for the reaction picker.
        "listSneedchatReactions" => (Some(serde_json::json!(backend::sneedchat::reaction_choices())), None),

        // What this account may do in the room a conversation shows.
        "sneedchatPowers" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => (Some(backend::sneedchat::powers(&buffer.account_id, &buffer.name)), None),
            _ => (None, Some("not a Sneedchat conversation".to_string())),
        },

        // A moderator's mute, ban or lifting of one, on somebody in the room
        // a conversation shows (or across the chat, `siteWide`).
        "sneedchatModerate" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => {
                let who = p_str(params, "who", "");
                let action = p_str(params, "action", "");
                let minutes = params.get("minutes").and_then(|m| m.as_u64());
                match backend::sneedchat::moderate(&buffer.account_id, &buffer.name, who, action, minutes, p_bool(params, "siteWide", false), p_str_opt(params, "reason")).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
            _ => (None, Some("not a Sneedchat conversation".to_string())),
        },

        // The account's side rooms, for choosing where to invite somebody.
        "sneedchatSideRooms" => match p_str_opt(params, "accountId") {
            Some(a) if a.starts_with("sneedchat:") => (Some(serde_json::json!(backend::sneedchat::side_rooms(a))), None),
            _ => (None, Some("sneedchatSideRooms requires a Sneedchat \"accountId\"".to_string())),
        },

        // People to invite, by name, from everyone the chat has shown the account.
        "searchSneedchatPeople" => match p_str_opt(params, "accountId") {
            Some(a) if a.starts_with("sneedchat:") => (Some(serde_json::json!(backend::sneedchat::search_people(state, a, p_str(params, "query", "")))), None),
            _ => (None, Some("searchSneedchatPeople requires a Sneedchat \"accountId\"".to_string())),
        },

        // Inviting somebody to a side room: the one `bufferId` shows, or a new
        // one. Answers the conversation they were invited into.
        "sneedchatInvite" => match p_str_opt(params, "accountId") {
            Some(a) if a.starts_with("sneedchat:") => {
                let to = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id == a).map(|b| b.name);
                match backend::sneedchat::invite(a, p_str(params, "who", ""), to.as_deref()).await {
                    Ok(name) => (Some(serde_json::json!({ "bufferId": crate::model::buffer_id(a, &name) })), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
            _ => (None, Some("sneedchatInvite requires a Sneedchat \"accountId\"".to_string())),
        },

        // A listed room's featured stream, and watching it with the room.
        "getSneedchatStream" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => (Some(backend::sneedchat::stream(&buffer.account_id, &buffer.name)), None),
            _ => (None, Some("getSneedchatStream requires a Sneedchat \"bufferId\"".to_string())),
        },
        "sneedchatWatchStream" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::watch_stream(&buffer.account_id, &buffer.name, p_bool(params, "watching", true)) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            _ => (None, Some("sneedchatWatchStream requires a Sneedchat \"bufferId\"".to_string())),
        },
        // A moderator features a stream (`url`) or takes it down (no `url`).
        "sneedchatSetStream" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::set_stream(&buffer.account_id, &buffer.name, p_str_opt(params, "url")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            _ => (None, Some("sneedchatSetStream requires a Sneedchat \"bufferId\"".to_string())),
        },

        // A group chat's name, set or (no `title`) cleared, by its owner.
        "sneedchatRenameGroup" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::rename_group(&buffer.account_id, &buffer.name, p_str_opt(params, "title")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            _ => (None, Some("sneedchatRenameGroup requires a Sneedchat \"bufferId\"".to_string())),
        },
        // Somebody taken out of a group chat, by its owner.
        "sneedchatRemoveMember" => match p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) {
            Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::remove_member(&buffer.account_id, &buffer.name, p_str(params, "who", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            _ => (None, Some("sneedchatRemoveMember requires a Sneedchat \"bufferId\"".to_string())),
        },

        // Bringing back a message that was taken down.
        "sneedchatRestore" => match (p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)), p_str_opt(params, "messageId")) {
            (Some(buffer), Some(msg)) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::restore(&buffer.account_id, msg).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            _ => (None, Some("sneedchatRestore requires a Sneedchat \"bufferId\" and \"messageId\"".to_string())),
        },

        // Whose daemon this is, for a frontend that found it by a name anybody could have taken (Windows; see ipc.rs).
        "proveOwner" => match crate::ipc::prove(p_str_opt(params, "nonce").unwrap_or_default()) {
            Ok(proof) => (Some(proof), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        },

        // Stop the daemon cleanly. A client that adopted an already-running
        // nobilis has no child process to signal, so this is the only way it
        // can stop one it did not spawn. Returns before the exit actually
        // happens - the daemon still has to send QUITs to every connected
        // network first, and the caller's socket closing is the real signal
        // that it is gone.
        "shutdown" => {
            // After a moment, not now. Requests are answered in their own
            // tasks, so the "ok" to this one is still on its way to the
            // connection loop - and a daemon that exits first answers the
            // request to stop by dropping the socket, which a client cannot
            // tell apart from a crash.
            let state = state.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                state.shutdown.notify_one();
            });
            (Some(ok_node()), None)
        }

        // Every protocol says whether an account can actually be added for
        // it. Listing the planned ones without that flag was a promise the
        // daemon could not keep: a client drawing this list offered Slack,
        // and the add call came back "unknown method" because no such arm
        // exists. Dropping them instead would lose the fact that they are
        // planned at all, which is a different thing from not existing and is
        // worth being able to say.
        //
        // What a client does with `available: false` is its own business.
        // moho's window hides those rather than greying them out - it also
        // knows which of these it has a sign-in form for, and offers the
        // intersection. That second half is the part the daemon cannot
        // answer: a protocol it speaks is not addable from a window that
        // cannot draw the form for it.
        // What this daemon actually is. Asked because it is not otherwise
        // answerable from inside a running client: a frontend and the daemon
        // it adopted are built and deployed separately, and either can be
        // older than the other without anything looking wrong.
        "version" => (
            Some(serde_json::json!({
                // Its version for a release build, "development" otherwise -
                // see build.rs.
                "version": env!("NOBILIS_VERSION_LABEL"),
                "commit": env!("NOBILIS_BUILD_COMMIT"),
                // The C decoder every Discord voice packet and soundboard
                // sound goes through (#251) - bundled in a release, the
                // system's own where one was installed when this was built.
                "opus": opus2::version(),
                // Where its log is kept (see logfile.rs), if a frontend has named a file.
                "logFile": crate::logfile::path().map(|p| p.display().to_string()),
            })),
            None,
        ),

        // The newest real release of a project, so a frontend can say when
        // there is one newer than itself. Null while the project has none.
        "latestRelease" => {
            let Some(repo) = p_str_opt(params, "repo") else {
                return (None, Some("latestRelease requires \"repo\"".to_string()));
            };
            match crate::releases::latest(repo).await {
                Ok(found) => (Some(serde_json::to_value(found).unwrap()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "listProtocols" => (
            Some(serde_json::json!([
                { "id": "irc", "name": "IRC", "available": true },
                { "id": "matrix", "name": "Matrix", "available": true },
                { "id": "discord", "name": "Discord", "available": true },
                // Kiwi Farms' own chat (Ephyra Chat). Its IRC/XMPP portal is
                // offered too, as an IRC network tile in the frontend; this is
                // the native protocol, with what the portal cannot carry.
                { "id": "sneedchat", "name": "Sneedchat", "available": true },
                { "id": "kick", "name": "Kick", "available": true },
                { "id": "steam", "name": "Steam", "available": true },
                { "id": "twitch", "name": "Twitch", "available": true },
                { "id": "telegram", "name": "Telegram", "available": true },
                { "id": "stoat", "name": "Stoat", "available": true },
                { "id": "fluxer", "name": "Fluxer", "available": true },
                { "id": "mattermost", "name": "Mattermost", "available": true },
                { "id": "signal", "name": "Signal", "available": true },
                { "id": "xmpp", "name": "XMPP", "available": true },
                { "id": "rocketchat", "name": "Rocket.Chat", "available": true },
                { "id": "googlechat", "name": "Google Chat", "available": true },
                { "id": "slack", "name": "Slack", "available": true },
            ])),
            None,
        ),

        "getBacklog" => match p_str_opt(params, "bufferId") {
            None => (None, Some("getBacklog requires \"bufferId\"".to_string())),
            Some(buffer_id) => {
                // Reading forward instead, for a reader who arrived in the
                // middle of a conversation and is coming back towards the
                // present. Answered on its own rather than falling through the
                // rest of this arm, none of which - the Discord catch-up, the
                // Kick cursor - is about that direction.
                let after = p_i64(params, "after", 0);
                if after > 0 {
                    let limit = p_i64(params, "limit", 200);
                    return match state.store.messages_after(buffer_id, after, limit) {
                        Ok(rows) => {
                            crate::unfurl::backlog_later(state, buffer_id, &rows);
                            (Some(serde_json::to_value(rows).unwrap_or_default()), None)
                        }
                        Err(e) => (None, Some(format!("{e:#}"))),
                    };
                }
                let before = p_i64(params, "before", 0);
                let limit = p_i64(params, "limit", 200);
                // A nonzero `before` means the frontend is paginating
                // (scrolled to the top asking for older messages), not
                // doing the initial open-a-buffer fetch - only then is it
                // worth trying to pull more from Discord first, since the
                // initial fetch is already covered by the backfill that
                // runs when the buffer is first discovered (see backend/
                // discord/history.rs's backfill_channel_history).
                if let Some(buffer) = state.runtime.get_buffer(buffer_id) {
                    if let (Some(channel_id), Some(cfg)) =
                        (state.runtime.get_discord_channel(buffer_id), state.accounts.get_discord(&buffer.account_id))
                    {
                        if before > 0 {
                            backend::discord::extend_history(state, &cfg.token, &cfg.user_id, cfg.display_name.as_deref(), buffer_id, &channel_id).await;
                        } else {
                            // Opening a conversation is the moment to find out
                            // what was said while the client was closed. Done
                            // here rather than for every channel at once on
                            // connect: a few hundred channels would mean a few
                            // hundred requests, most for conversations nobody
                            // is about to read.
                            // A conversation never read here is read for the first time now; one that has been is asked
                            // only about what came after.
                            if state.store.has_messages(buffer_id).unwrap_or(true) {
                                backend::discord::catch_up_channel(state, &cfg.token, &cfg.user_id, cfg.display_name.as_deref(), buffer_id, &channel_id).await;
                            } else {
                                backend::discord::backfill_channel_history(state, &cfg.token, &cfg.user_id, cfg.display_name.as_deref(), buffer_id, &channel_id).await;
                            }
                        }
                    }
                    // Steam keeps every conversation: opening one asks for its
                    // recent end, and scrolling to the top for the part before.
                    // Best-effort - failing to reach Steam leaves what is
                    // stored, which is what is returned below either way.
                    if buffer.account_id.starts_with("steam:") {
                        let fetched = if backend::steam::chatgroups::is_room(&buffer) {
                            backend::steam::chatgroups::history(state, &buffer, (before > 0).then_some(before)).await
                        } else if before > 0 {
                            backend::steam::history::older(state, &buffer, before).await
                        } else {
                            backend::steam::history::open(state, &buffer).await
                        };
                        if let Err(e) = fetched {
                            tracing::debug!("steam history: {e}");
                        }
                    }
                    // Telegram keeps every message too: opening a conversation asks for its recent end, scrolling to
                    // the top for the part before. Best-effort, like Steam's.
                    if buffer.account_id.starts_with("telegram:") {
                        let fetched = if before > 0 { backend::telegram::history::older(state, &buffer, before).await } else { backend::telegram::history::open(state, &buffer).await };
                        if let Err(e) = fetched {
                            tracing::debug!("telegram history: {e:#}");
                        }
                    }
                    // Stoat keeps every message: opening a conversation asks for its recent end, and scrolling to the
                    // top asks for the page before the oldest one held (its paging is by message id, not by time).
                    if buffer.account_id.starts_with("stoat:") {
                        if let Some(handle) = state.runtime.stoat_handle(&buffer.account_id) {
                            let cursor = if before > 0 { state.store.oldest_msg_id(buffer_id).ok().flatten() } else { None };
                            if let Err(e) = backend::stoat::messages::history(state, &handle, &buffer, cursor.as_deref()).await {
                                tracing::debug!("stoat history: {e:#}");
                            }
                        }
                    }
                    // Sneedchat pages back through the room's log from the
                    // oldest entry held; opening a room has its replay already.
                    if before > 0 && buffer.account_id.starts_with("sneedchat:") {
                        if let Err(e) = backend::sneedchat::older_history(state, &buffer.account_id, &buffer.name).await {
                            tracing::debug!("sneedchat history: {e:#}");
                        }
                    }
                    // Fluxer too: its history is paged by message id.
                    if buffer.account_id.starts_with("fluxer:") {
                        if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id) {
                            let cursor = if before > 0 { state.store.oldest_msg_id(buffer_id).ok().flatten() } else { None };
                            if let Err(e) = backend::fluxer::messages::history(state, &handle, &buffer, cursor.as_deref()).await {
                                tracing::debug!("fluxer history: {e:#}");
                            }
                        }
                    }
                    // Mattermost's history is paged by post id, going back from the oldest held.
                    if buffer.account_id.starts_with("mattermost:") {
                        if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id) {
                            let cursor = if before > 0 { state.store.oldest_msg_id(buffer_id).ok().flatten() } else { None };
                            if let Err(e) = backend::mattermost::messages::history(state, &handle, &buffer, cursor.as_deref()).await {
                                tracing::debug!("mattermost history: {e:#}");
                            }
                        }
                    }
                    // Slack's history is paged by `ts`, going back from the oldest held.
                    // The newest page is asked for the first time a conversation is opened on a connection: one message heard
                    // in it does not mean what came before is held.
                    if buffer.account_id.starts_with("slack:") {
                        if let Some(handle) = state.runtime.slack_handle(&buffer.account_id).filter(|h| before > 0 || backend::slack::messages::first_opened(h, buffer_id)) {
                            let cursor = if before > 0 { state.store.oldest_msg_id(buffer_id).ok().flatten() } else { None };
                            if let Err(e) = backend::slack::messages::history(state, &handle, &buffer, cursor.as_deref()).await {
                                tracing::debug!("slack history: {e:#}");
                            }
                        }
                    }
                    // Google Chat's topics have no cursor: reading further back asks for more of the newest ones.
                    if buffer.account_id.starts_with("googlechat:") {
                        if let Some(handle) = state.runtime.googlechat_handle(&buffer.account_id) {
                            if let Err(e) = backend::googlechat::messages::history(state, &handle, &buffer, before > 0).await {
                                tracing::debug!("googlechat history: {e:#}");
                            }
                        }
                    }
                    if buffer.account_id.starts_with("rocketchat:") {
                        if let Some(handle) = state.runtime.rocketchat_handle(&buffer.account_id) {
                            let before_ts = if before > 0 { Some(before) } else { None };
                            if let Err(e) = backend::rocketchat::messages::history(state, &handle, &buffer, before_ts).await {
                                tracing::debug!("rocketchat history: {e:#}");
                            }
                        }
                    }
                    // XMPP's archive is read for the person, going back from the oldest message held; what it returns
                    // overlaps what is stored and the store ignores ids it has.
                    if buffer.account_id.starts_with("xmpp:") {
                        if let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) {
                            let oldest = if before > 0 { state.store.oldest_ts(buffer_id).ok().flatten().unwrap_or(0) } else { 0 };
                            backend::xmpp::mam::scrollback(state, &handle, &buffer, oldest).await;
                        }
                    }
                    // Kick pages back through its own history endpoint,
                    // continuing from where the last page stopped rather than
                    // by timestamp - the endpoint is cursor-based, and asking
                    // by time would re-fetch the same page forever.
                    if before > 0 && buffer.account_id.starts_with("kick:") {
                        if let Some(channel) = state.runtime.kick_channel(buffer_id) {
                            // No cursor means the start has been reached; the
                            // store already holds everything there is.
                            if let Some(cursor) = channel.history_cursor {
                                if let Ok(http) = backend::kick::api::client() {
                                    let next = backend::kick::backfill(
                                        state,
                                        &http,
                                        &buffer.account_id,
                                        &channel.slug,
                                        channel.channel_id,
                                        Some(&cursor),
                                    )
                                    .await;
                                    state.runtime.set_kick_history_cursor(buffer_id, next);
                                }
                            }
                        }
                    }

                    // IRC pages back through CHATHISTORY, where the server
                    // has it. Unlike the other two this is not a request with
                    // a reply - the history arrives as ordinary messages on
                    // the same connection - so there is nothing to await, and
                    // the store is watched instead until the page lands or it
                    // becomes clear nothing is coming.
                    //
                    // Crude, and the honest shape of the problem: a batch
                    // ending is not something this call can be handed. What it
                    // buys is that the page returned below already contains
                    // the history, rather than the history arriving afterwards
                    // as live messages and being appended to the bottom of a
                    // conversation it belongs at the top of.
                    if before > 0
                        && buffer.kind == "channel"
                        && state.runtime.irc_has_chathistory(&buffer.account_id)
                    {
                        if let Some(sender) = state.runtime.irc_sender(&buffer.account_id) {
                            if let Some(request) = backend::irc::chathistory_before(&buffer.name, before) {
                                let had = state.store.get_backlog(buffer_id, before, limit).map(|m| m.len()).unwrap_or(0);
                                if sender.send(request).is_ok() {
                                    backend::irc::await_history(state, buffer_id, before, limit, had).await;
                                }
                            }
                        }
                    }

                    // Matrix pages back through /messages the same way, and
                    // only when paginating: the initial open is served from
                    // what sync already delivered, and fetching history for
                    // every buffer somebody merely clicks on would be a
                    // request per glance.
                    if before > 0 && buffer.account_id.starts_with("matrix:") {
                        if let Err(e) = backend::matrix::backfill(state, &buffer.account_id, buffer_id, 50).await {
                            tracing::debug!("matrix backfill: {e}");
                        }
                    }
                }
                match state.store.get_backlog(buffer_id, before, limit) {
                    Ok(messages) => {
                        // Discord's CDN links lapse about a day after they are
                        // issued, so scrollback this far back routinely carries
                        // dead ones. Re-sign them in the background: one history
                        // read re-signs every attachment in the page it returns,
                        // so a screenful costs one request rather than one per
                        // image. The page returns immediately either way - cached
                        // previews are already showing, and re-signed links
                        // arrive as messageUpdated.
                        backend::discord::resign_stale_attachments(state.clone(), buffer_id.to_string(), &messages);
                        // And any link in it that was stored without a card.
                        crate::unfurl::backlog_later(state, buffer_id, &messages);
                        (Some(serde_json::to_value(messages).unwrap()), None)
                    }
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
        },

        "subscribe" => match p_str_opt(params, "bufferId") {
            None => (None, Some("subscribe requires \"bufferId\"".to_string())),
            Some(buffer_id) => {
                subscriptions.lock().unwrap().insert(buffer_id.to_string());
                // Replay the last-known member list immediately - a fresh
                // subscribe otherwise only sees *future* presenceChange
                // pushes (join/part/etc.), leaving the userlist empty
                // until the next incremental change (see Runtime::
                // set_presence's doc comment).
                if let Some(members) = state.runtime.get_presence(buffer_id) {
                    let mut change = serde_json::json!({ "bufferId": buffer_id, "members": members });
                    if let Some(total) = state.runtime.get_presence_total(buffer_id) {
                        change["total"] = serde_json::json!(total);
                    }
                    state.events.emit("presenceChange", change);
                }
                // Read markers are replayed for the same reason: they arrive
                // on sync and are not repeated once they stop moving, so a
                // window opened afterwards would show none until somebody
                // read something new.
                backend::matrix::replay_read_receipts(state, buffer_id);

                // A call already happening in this room. Replayed for the
                // same reason the roster is: it is state rather than news, so
                // a window opened after it started would show no sign of it
                // until somebody joined or left - which on a call of two
                // people already talking is never.
                if let Some(room_id) = state.runtime.get_matrix_room(buffer_id) {
                    let account_id = state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default();
                    let now = chrono::Utc::now().timestamp_millis();
                    let members: Vec<serde_json::Value> = state
                        .runtime
                        .matrix_call_members(&account_id, &room_id)
                        .into_iter()
                        .filter(|m| m["membership"]["expires_ts"].as_i64().unwrap_or(0) > now)
                        .collect();
                    if !members.is_empty() {
                        state.events.emit(
                            "matrixCallMembers",
                            serde_json::json!({ "accountId": account_id, "bufferId": buffer_id, "members": members }),
                        );
                    }
                }

                // Whether this account may moderate a Twitch channel, which Twitch
                // says once on joining and a window opened later missed.
                if let Some(moderator) = state.runtime.twitch_rights(buffer_id) {
                    state.events.emit("twitchRights", serde_json::json!({ "bufferId": buffer_id, "moderator": moderator }));
                }
                // And what a Kick channel is broadcasting, which changes while
                // nobody is looking: a viewer count from an hour ago is worse
                // than none, so opening the channel asks again.
                if let Some(stream) = state.runtime.kick_stream(buffer_id) {
                    state.events.emit("kickStream", stream);
                }
                // A poll or prediction already running when you opened the
                // channel: the events only carry the ones that change while
                // you are watching.
                for card in state.runtime.live_cards_for(buffer_id) {
                    // Only while it still means something. A card kept from
                    // an hour ago is not news to a window opening now, and
                    // one whose clock ran out before you arrived would open
                    // the conversation with somebody else's finished poll
                    // across the top of it.
                    if !backend::kick::card_is_current(&card) {
                        continue;
                    }
                    state.events.emit("pollCard", serde_json::json!({
                        "bufferId": buffer_id,
                        "kind": card["kind"].clone(),
                        "poll": card,
                    }));
                }
                // Asked of the account rather than of the channel: a window
                // restores the conversation it had open before the account
                // has finished connecting, and a gate on the channel's own
                // ids meant the poll and the prediction running right now
                // were never asked about at all. The refreshers wait for the
                // channel themselves.
                // What this channel already has pinned, for a window that has
                // just opened it. Held rather than only broadcast, the same
                // way a live poll card is.
                backend::kick::pins::replay(state, buffer_id);
                // Only refresh live Kick chat cards/pins/stream on subscribe when the
                // channel is already connected: subscribing to every buffer at startup
                // must not trigger per-channel HTTP bursts for idle channels. On-demand
                // connect refreshes them as the channel comes up.
                if state.runtime.get_buffer(buffer_id).is_some_and(|b| b.account_id.starts_with("kick:"))
                    && state.runtime.channel_state_of(buffer_id) == Some(crate::model::ChannelState::Connected)
                {
                    let (state, buffer_id) = (state.clone(), buffer_id.to_string());
                    tokio::spawn(async move {
                        backend::kick::refresh_stream(&state, &buffer_id).await;
                        backend::kick::refresh_poll(&state, &buffer_id).await;
                        backend::kick::refresh_prediction(&state, &buffer_id).await;
                        backend::kick::pins::refresh_pin(&state, &buffer_id).await;
                    });
                }
                (Some(ok_node()), None)
            }
        },

        // Tells the daemon which on-demand Kick/Twitch channels a window or
        // stream player is currently showing. Scoped to `(client_id, viewerId)`,
        // and released automatically if this IPC client disconnects or crashes.
        "setChannelViewing" => {
            let viewer_id = p_str(params, "viewerId", "default");
            let buffer_ids: std::collections::HashSet<String> = params
                .get("bufferIds")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|id| {
                            state
                                .runtime
                                .get_buffer(id)
                                .is_some_and(|b| crate::model::is_on_demand_channel(&b.account_id, &b.kind))
                        })
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            state.runtime.demand_set_viewer(state, client_id, viewer_id, buffer_ids);
            (Some(ok_node()), None)
        }

        // Per-channel autojoin for Kick and Twitch channels.
        "setChannelAutojoin" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("setChannelAutojoin requires \"bufferId\"".to_string()));
            };
            let Some(autojoin) = params.get("autojoin").and_then(|v| v.as_bool()) else {
                return (None, Some("setChannelAutojoin requires boolean \"autojoin\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if !crate::model::is_on_demand_channel(&buffer.account_id, &buffer.kind) {
                return (None, Some("autojoin is only for Kick and Twitch channels".to_string()));
            }
            if let Err(e) = state.accounts.set_channel_autojoin(&buffer.account_id, &buffer.name, autojoin) {
                return (None, Some(format!("{e:#}")));
            }
            state.runtime.set_buffer_channel_flags(state, buffer_id, Some(autojoin), None);
            let effective = state.accounts.is_effective_autojoin(&buffer.account_id, &buffer.name);
            state.runtime.demand_set_autojoin(state, buffer_id, effective);
            (Some(serde_json::json!({ "bufferId": buffer_id, "autojoin": autojoin })), None)
        }

        // Per-channel "Notify me when live" for Kick and Twitch channels.
        "setChannelNotifyLive" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("setChannelNotifyLive requires \"bufferId\"".to_string()));
            };
            let Some(notify_live) = params.get("notifyLive").and_then(|v| v.as_bool()) else {
                return (None, Some("setChannelNotifyLive requires boolean \"notifyLive\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if !crate::model::is_on_demand_channel(&buffer.account_id, &buffer.kind) {
                return (None, Some("live alerts are only for Kick and Twitch channels".to_string()));
            }
            if let Err(e) = state.accounts.set_channel_notify_live(&buffer.account_id, &buffer.name, notify_live) {
                return (None, Some(format!("{e:#}")));
            }
            if notify_live {
                // If already live when turned on, remember the current stream so
                // toggling the entry on does not immediately fire a stale alert.
                state.runtime.seed_live_notifier_if_live(buffer_id);
            }
            state.runtime.set_buffer_channel_flags(state, buffer_id, None, Some(notify_live));
            (Some(serde_json::json!({ "bufferId": buffer_id, "notifyLive": notify_live })), None)
        }

        // Daemon-wide per-service autojoin-all switches for Kick and Twitch.
        "getChannelPrefs" => {
            let prefs = state.accounts.channel_prefs();
            (
                Some(serde_json::json!({
                    "kickAutojoinAll": prefs.kick_autojoin_all,
                    "twitchAutojoinAll": prefs.twitch_autojoin_all,
                })),
                None,
            )
        }

        "setChannelPrefs" => {
            let kick = params.get("kickAutojoinAll").and_then(|v| v.as_bool());
            let twitch = params.get("twitchAutojoinAll").and_then(|v| v.as_bool());
            match state.accounts.set_channel_prefs(kick, twitch) {
                Ok(prefs) => {
                    let payload = serde_json::json!({
                        "kickAutojoinAll": prefs.kick_autojoin_all,
                        "twitchAutojoinAll": prefs.twitch_autojoin_all,
                    });
                    state.events.emit("channelPrefsChanged", payload.clone());
                    if kick.is_some() {
                        state.runtime.demand_reconcile_service(state, "kick:");
                    }
                    if twitch.is_some() {
                        state.runtime.demand_reconcile_service(state, "twitch:");
                    }
                    (Some(payload), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Retries an on-demand Kick or Twitch channel that is failed or idle.
        "retryChannelConnect" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("retryChannelConnect requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if !crate::model::is_on_demand_channel(&buffer.account_id, &buffer.kind) {
                return (None, Some("retryChannelConnect is only for Kick and Twitch channels".to_string()));
            }
            state.runtime.dispatch_demand_action(
                state,
                crate::channel_demand::DemandAction::Connect(buffer_id.to_string()),
            );
            (Some(ok_node()), None)
        }

        "unsubscribe" => {
            if let Some(buffer_id) = p_str_opt(params, "bufferId") {
                subscriptions.lock().unwrap().remove(buffer_id);
            }
            (Some(ok_node()), None)
        }

        "addAccount" => {
            let (nick, host) = match (p_str_opt(params, "nick"), p_str_opt(params, "host")) {
                (Some(n), Some(h)) => (n, h),
                _ => return (None, Some("addAccount requires \"nick\" and \"host\"".to_string())),
            };
            let config = IrcAccountConfig {
                notify: String::new(),
                nick: nick.to_string(),
                host: host.to_string(),
                port: params.get("port").and_then(|v| v.as_u64()).map(|v| v as u16),
                ssl: p_bool(params, "ssl", true),
                sasl: p_bool(params, "sasl", false),
                sasl_user: p_str_opt(params, "saslUser").map(String::from),
                password: p_str_opt(params, "password").map(String::from),
                realname: p_str_opt(params, "realname").map(String::from),
                username: p_str_opt(params, "username").map(String::from),
                quit_message: p_str_opt(params, "quitMessage").map(String::from),
                allow_plaintext_sasl: p_bool(params, "allowPlaintextSasl", false),
                reconnect_for_sasl: p_bool(params, "reconnectForSasl", false),
                sasl_mechanism: p_str_opt(params, "saslMechanism").map(String::from),
                sasl_cert_path: p_str_opt(params, "saslCertPath").map(String::from),
                sasl_cert_pass: p_str_opt(params, "saslCertPass").map(String::from),
                // A link can name channels, so a new account can arrive with
                // somewhere to be rather than connecting to nothing.
                autojoin: p_str_opt(params, "autojoin").unwrap_or("").to_string(),
                nickserv_password: None,
                display_name: None,
                use_tor: p_bool(params, "useTor", false),
                // Never strict at sign-in; the account store keeps an existing
                // account's strict routing across a re-login.
                strict_route: false,
                tor_proxy: None,
            };
            match state.accounts.add_irc(config.clone()) {
                Ok(None) => (None, Some("account already exists".to_string())),
                Ok(Some(saved)) => {
                    backend::irc::spawn(state.clone(), saved.clone());
                    let account = crate::accounts::irc_account_to_json(&saved, "connecting");
                    (Some(serde_json::to_value(account).unwrap()), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "removeAccount" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => {
                if id.starts_with("slack:") && !p_bool(params, "gone", false) {
                    backend::slack::workspaces::removed(state, id);
                }
                // Stops a live connection OR cancels one still stuck
                // connecting - either way, don't leave an orphaned task
                // running against an account we're about to delete.
                state.runtime.disconnect(state, id);
                // Without this, its channels/DMs/server buffer would
                // linger in listBuffers indefinitely (nothing else clears
                // them - disconnecting alone doesn't).
                state.runtime.remove_buffers_for_account(state, id);
                // Its guilds would otherwise stay in the rail with nothing
                // under them.
                state.runtime.clear_buffer_groups_for_account(id);
                // Its highlight words live in their own file rather than on
                // the account, so removing the account has to say so - or
                // they would come back with an account added under the same
                // name later.
                state.highlights.forget(id);
                state.ignores.forget(id);
                state.notify_levels.forget_account(id);
                state.runtime.demand_forget_account(id);
                // And the Discord session kept for a restart to resume: a removed account must not leave its
                // servers and friends in a file.
                backend::discord::session_store::forget(id);
                backend::discord::send_guard::forget_account(id);
                // And everything else this process is holding about it: the
                // seventy-odd maps keyed by the account or by one of its
                // buffers. In memory only, so it mattered exactly when
                // somebody removed an account and added it again without
                // restarting - which is what removing it was usually an
                // attempt to fix.
                state.runtime.forget_account(id);
                // The scrollback, which is the largest thing left behind: ten
                // thousand messages for one account here. Left in place they
                // reappear under an account added with the same id, as the
                // old conversation rather than the new one.
                match state.store.forget_account(id) {
                    Ok(0) => {}
                    Ok(rows) => tracing::info!("removed {rows} stored row(s) for {id}"),
                    Err(e) => tracing::warn!("could not clear the scrollback for {id}: {e}"),
                }
                // The Matrix crypto store: device keys and Olm sessions, which
                // are what make this installation *that device*. Adding the
                // account again with these still here adopts a device the
                // homeserver may have forgotten, holding sessions with people
                // whose keys have moved on - which looks like a room that will
                // not decrypt.
                if id.starts_with("matrix:") {
                    backend::matrix::crypto::forget(&crate::default_data_dir(), id);
                }
                // And any half-built Go Live handshake, which lives outside
                // the runtime for the same reason the voice one does.
                if id.starts_with("discord:") {
                    backend::discord::golive::forget(id);
                }
                // A Twitch sign-in is ended at Twitch as well, so removing the
                // account here does not leave a token good for four more
                // hours and a refresh token good for thirty days. Best effort:
                // the account is removed either way.
                let twitch_tokens = state.accounts.get_twitch(id).filter(|a| a.is_signed_in()).map(|a| (a.access_token, a.refresh_token, a.use_tor));
                // A Telegram session is ended at Telegram too, and its file taken away.
                let telegram_account = state.accounts.get_telegram(id);
                // A Stoat session this client made is ended at Stoat; a token that was pasted belongs to another app
                // of the person's, which ending would sign out.
                let stoat_session = state.accounts.get_stoat(id).filter(|a| !a.session_id.is_empty());
                // The same for Fluxer: only a session moho made is ended there.
                let fluxer_session = state.accounts.get_fluxer(id).filter(|a| a.made_here && !a.token.is_empty());
                // A Mattermost session made here is ended at the server; a personal access token is left alone.
                let mattermost_account = state.accounts.get_mattermost(id);
                let rocketchat_session = state.accounts.get_rocketchat(id).filter(|a| a.made_here && !a.auth_token.is_empty());
                // A Signal device is taken off the account at Signal, and its file deleted.
                let signal_account = state.accounts.get_signal(id);
                match state.accounts.remove(id) {
                    Ok(true) => {
                        if let Some(config) = stoat_session {
                            tokio::spawn(async move {
                                let route = crate::net::route::SignInRoute::capture("stoat-logout", false, config.use_tor);
                                if route.prepare(|_| {}).await.is_ok() {
                                    let api = backend::stoat::api::Api::new(route.key(), &config.instance, Some(config.token.clone()));
                                    let _ = api.post("/auth/session/logout", &serde_json::json!({})).await;
                                }
                            });
                        }
                        state.runtime.clear_stoat_handle(id);
                        if let Some(config) = fluxer_session {
                            tokio::spawn(async move {
                                let route = crate::net::route::SignInRoute::capture("fluxer-logout", false, config.use_tor);
                                if route.prepare(|_| {}).await.is_ok() {
                                    let origin = if config.instance.is_empty() { backend::fluxer::discovery::DEFAULT_ORIGIN.to_string() } else { config.instance.clone() };
                                    if let Ok(instance) = backend::fluxer::discovery::fetch(route.key(), &origin).await {
                                        let api = backend::fluxer::api::Api::new(route.key(), &instance.api, Some(config.token.clone()));
                                        let _ = api.post("/auth/logout", &serde_json::Value::Null).await;
                                    }
                                }
                            });
                        }
                        state.runtime.clear_fluxer_handle(id);
                        if let Some(config) = mattermost_account {
                            tokio::spawn(async move {
                                let router = crate::net::route::router();
                                router.mark(&config.account_id(), config.use_tor);
                                if !router.routed(&config.account_id()) || router.ready(|_| {}).await.is_ok() {
                                    backend::mattermost::login::end_session(&config).await;
                                }
                            });
                        }
                        state.runtime.clear_mattermost_handle(id);
                        state.runtime.clear_slack_handle(id);
                        if let Some(config) = rocketchat_session {
                            tokio::spawn(async move {
                                let route = crate::net::route::SignInRoute::capture("rocketchat-logout", false, config.use_tor);
                                if route.prepare(|_| {}).await.is_ok() {
                                    let api = backend::rocketchat::api::Api::new(
                                        route.key(),
                                        &config.server_url,
                                        Some(config.user_id.clone()),
                                        Some(config.auth_token.clone()),
                                    );
                                    let _ = backend::rocketchat::login::logout(&api).await;
                                }
                            });
                        }
                        state.runtime.clear_rocketchat_handle(id);
                        // A Google session is the browser's: nothing is ended at Google, the cookies are just forgotten.
                        state.runtime.clear_googlechat_handle(id);
                        if let Some(config) = signal_account {
                            backend::signal::unlink::start(state, config.aci, config.use_tor || crate::net::route::router().tunnel_all());
                        }
                        backend::xmpp::transport::forget_refused(id);
                        if let Some(config) = telegram_account {
                            backend::telegram::folders::forget(&config.account_id());
                            let state = state.clone();
                            tokio::spawn(async move {
                                let router = crate::net::route::router();
                                router.mark(&config.account_id(), config.use_tor);
                                if !router.routed(&config.account_id()) || router.ready(|_| {}).await.is_ok() {
                                    backend::telegram::connect::sign_out(&state, &config).await;
                                }
                            });
                        }
                        if let Some((access, refresh, use_tor)) = twitch_tokens {
                            tokio::spawn(async move {
                                let route = crate::net::route::SignInRoute::capture("twitch-revoke", false, use_tor);
                                if route.prepare(|_| {}).await.is_ok() {
                                    if let Ok(http) = backend::twitch::client_routed(route.routed()) {
                                        let _ = backend::twitch::auth::revoke(&http, backend::twitch::auth::ID_ROOT, &access).await;
                                        let _ = backend::twitch::auth::revoke(&http, backend::twitch::auth::ID_ROOT, &refresh).await;
                                    }
                                }
                            });
                        }
                        state.accounts.mark_all_in_router(crate::net::route::router());
                        (Some(ok_node()), None)
                    }
                    Ok(false) => (None, Some("no such account".to_string())),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
        },

        "setAccountConnected" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => {
                let connect = p_bool(params, "connected", true);
                if connect {
                    if !state.accounts.has_account(id) {
                        return (None, Some("no such account".to_string()));
                    }
                    if let Err(e) = state.accounts.set_disconnected(id, false) {
                        return (None, Some(format!("{e:#}")));
                    }
                    if id.starts_with("discord:") {
                        match state.accounts.get_discord(id) {
                            Some(cfg) => {
                                backend::discord::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("sneedchat:") {
                        match state.accounts.get_sneedchat(id) {
                            Some(cfg) => {
                                backend::sneedchat::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("matrix:") {
                        match state.accounts.get_matrix(id) {
                            Some(cfg) => {
                                backend::matrix::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("kick:") {
                        match state.accounts.get_kick(id) {
                            Some(cfg) => {
                                backend::kick::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("steam:") {
                        match state.accounts.get_steam(id) {
                            Some(cfg) => {
                                backend::steam::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("twitch:") {
                        match state.accounts.get_twitch(id) {
                            Some(cfg) => {
                                backend::twitch::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("telegram:") {
                        match state.accounts.get_telegram(id) {
                            Some(cfg) => {
                                backend::telegram::connect::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("stoat:") {
                        match state.accounts.get_stoat(id) {
                            Some(cfg) => {
                                backend::stoat::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("fluxer:") {
                        match state.accounts.get_fluxer(id) {
                            Some(cfg) => {
                                backend::fluxer::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("signal:") {
                        match state.accounts.get_signal(id) {
                            Some(cfg) => {
                                backend::signal::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("xmpp:") {
                        match state.accounts.get_xmpp(id) {
                            Some(cfg) => {
                                backend::xmpp::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("mattermost:") {
                        match state.accounts.get_mattermost(id) {
                            Some(cfg) => {
                                backend::mattermost::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("slack:") {
                        match state.accounts.get_slack(id) {
                            Some(cfg) => {
                                backend::slack::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("rocketchat:") {
                        match state.accounts.get_rocketchat(id) {
                            Some(cfg) => {
                                backend::rocketchat::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else if id.starts_with("googlechat:") {
                        match state.accounts.get_googlechat(id) {
                            Some(cfg) => {
                                backend::googlechat::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    } else {
                        match state.accounts.get_irc(id) {
                            Some(cfg) => {
                                backend::irc::spawn(state.clone(), cfg);
                                (Some(ok_node()), None)
                            }
                            None => (None, Some("no such account".to_string())),
                        }
                    }
                } else if state.accounts.has_account(id) {
                    if let Err(e) = state.accounts.set_disconnected(id, true) {
                        return (None, Some(format!("{e:#}")));
                    }
                    if !state.runtime.disconnect(state, id) {
                        state.runtime.set_conn_state(state, id, crate::runtime::ConnState::Disconnected, None);
                    }
                    (Some(ok_node()), None)
                } else if state.runtime.disconnect(state, id) {
                    (Some(ok_node()), None)
                } else {
                    (None, Some("no such account".to_string()))
                }
            }
        },

        "setAccountAutojoin" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => account_mutation_result(state.accounts.set_autojoin(id, p_str(params, "channels", ""))),
        },

        "setAccountNickservPassword" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => account_mutation_result(state.accounts.set_nickserv_password(id, p_str(params, "password", ""))),
        },

        // The words that count besides your name.
        //
        // Global ones and one account's own are the same call with and
        // without an account: they are the same kind of thing, and a message
        // only has to match one of them.
        // A page of the channel directory `/list` gathered: the network's
        // channels matching a word, busiest first. The window searches here
        // rather than being sent forty thousand of them.
        "getIrcChannels" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("getIrcChannels requires \"accountId\"".to_string()));
            };
            let query = p_str_opt(params, "query").unwrap_or("");
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(200).min(1000) as usize;
            let (total, matching, channels) = state.runtime.irc_channels(account_id, query, limit);
            (Some(serde_json::json!({ "total": total, "matching": matching, "channels": channels })), None)
        }

        // Reads a Discord conversation's latest messages again for their cards,
        // for the ones stored before the card reader knew all of the shape.
        "rereadDiscordEmbeds" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("rereadDiscordEmbeds requires \"bufferId\"".to_string()));
            };
            match backend::discord::reread_embeds(state, buffer_id).await {
                Ok(updated) => (Some(serde_json::json!({ "updated": updated })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "getHighlightKeywords" => (
            Some(serde_json::json!({ "global": state.highlights.global() })),
            None,
        ),

        "setHighlightKeywords" => {
            let Some(words) = params.get("keywords").and_then(|v| v.as_array()) else {
                return (None, Some("setHighlightKeywords requires \"keywords\"".to_string()));
            };
            let words: Vec<String> = words.iter().filter_map(|w| w.as_str().map(str::to_string)).collect();
            match p_str_opt(params, "accountId").filter(|id| !id.is_empty()) {
                Some(account_id) => {
                    if state.runtime.list_accounts(state).iter().all(|a| a.id != account_id) {
                        return (None, Some("no such account".to_string()));
                    }
                    // No event: the account carries its own words, and the
                    // client re-reads the accounts after a change it made -
                    // which is how every other per-account setting here
                    // finds its way back onto the screen.
                    state.highlights.set_account(account_id, words);
                }
                None => state.highlights.set_global(words),
            }
            (Some(serde_json::json!({ "global": state.highlights.global() })), None)
        }

        "setAccountDisplayName" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => {
                let renamed = account_mutation_result(state.accounts.set_display_name(id, p_str(params, "name", "")));
                // The rail entry carries the same name, and it is built from
                // the account rather than stored - so nothing would have told
                // anybody it changed, and the heading above the channel list
                // kept the old name until the client was restarted.
                if renamed.1.is_none() {
                    if let Some(account) = state.runtime.list_accounts(state).into_iter().find(|a| a.id == id) {
                        state.events.emit(
                            "bufferGroupChange",
                            serde_json::to_value(account_group(&account)).unwrap(),
                        );
                    }
                }
                renamed
            }
        },

        "setAccountSasl" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => account_mutation_result(state.accounts.set_sasl(
                id,
                p_bool(params, "enabled", false),
                p_str(params, "saslUser", ""),
                p_str(params, "password", ""),
                p_bool(params, "allowPlaintextSasl", false),
                p_str_opt(params, "saslMechanism"),
                p_str_opt(params, "saslCertPath"),
                p_str_opt(params, "saslCertPass"),
            )),
        },

        "setIrcReconnectForSasl" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => account_mutation_result(state.accounts.set_irc_reconnect_for_sasl(id, p_bool(params, "enabled", false))),
        },

        "joinBuffer" => {
            let (id, name) = match (p_str_opt(params, "accountId"), p_str_opt(params, "name")) {
                (Some(a), Some(n)) => (a, n),
                _ => return (None, Some("joinBuffer requires a known \"accountId\" and \"name\"".to_string())),
            };
            // Kick has no join to perform: a channel is a streamer, and naming
            // one is the whole of it. So this is "start watching", which the
            // connection does by subscribing its existing socket - and the
            // handle is remembered once Kick has said it is a channel, so it
            // comes back tomorrow.
            if id.starts_with("kick:") {
                let slug = backend::kick::api::normalise_slug(name);
                if slug.is_empty() {
                    return (None, Some(format!("\"{name}\" is not a Kick handle")));
                }
                let Some(sender) = state.runtime.kick_sender(id) else {
                    return (None, Some("that Kick account is not connected".to_string()));
                };
                // Remembered by the connection once Kick has said the handle
                // is a channel, not here: saved first, a typo was asked for
                // on every connect for good, with no buffer to close it by.
                let (reply, answer) = tokio::sync::oneshot::channel();
                if sender.send(backend::kick::Command::Join(slug, Some(reply))).is_err() {
                    return (None, Some("that Kick account is not connected".to_string()));
                }
                // Waited for, so a refusal reaches the person who asked
                // rather than nobody. Bounded: looking a channel up goes
                // through Kick's API, over Tor for a routed account.
                return match tokio::time::timeout(std::time::Duration::from_secs(45), answer).await {
                    Ok(Ok(Ok(()))) => (Some(ok_node()), None),
                    Ok(Ok(Err(e))) => (None, Some(e)),
                    Ok(Err(_)) => (None, Some("the Kick connection dropped before the channel opened".to_string())),
                    Err(_) => (None, Some("Kick took too long to answer for that channel".to_string())),
                };
            }
            // Twitch is the same shape: a channel is a streamer, naming one is
            // the whole of joining it, and the connection remembers it once
            // Twitch has said it is there.
            // A Stoat server is joined by an invite link or code.
            if id.starts_with("stoat:") {
                let Some(handle) = state.runtime.stoat_handle(id) else {
                    return (None, Some("that Stoat account is not connected".to_string()));
                };
                return match backend::stoat::people::join_invite(state, &handle, name).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            // A Mattermost team (by name or invite link) or channel (`team/channel`, or a channel's name in any team).
            if id.starts_with("mattermost:") {
                let Some(handle) = state.runtime.mattermost_handle(id) else {
                    return (None, Some("that Mattermost account is not connected".to_string()));
                };
                return match backend::mattermost::manage::join(state, &handle, name).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            // A Slack channel, by its name, its id or a link to it.
            if id.starts_with("slack:") {
                let Some(handle) = state.runtime.slack_handle(id) else {
                    return (None, Some("that Slack account is not connected".to_string()));
                };
                return match backend::slack::manage::join(state, &handle, name).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            if id.starts_with("googlechat:") {
                let Some(handle) = state.runtime.googlechat_handle(id) else {
                    return (None, Some("that Google Chat account is not connected".to_string()));
                };
                return match backend::googlechat::people::join_or_dm(state, &handle, name).await {
                    Ok(_) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            // A Fluxer guild too.
            if id.starts_with("fluxer:") {
                let Some(handle) = state.runtime.fluxer_handle(id) else {
                    return (None, Some("that Fluxer account is not connected".to_string()));
                };
                return match backend::fluxer::people::join_invite(state, &handle, name).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            if id.starts_with("telegram:") {
                return match backend::telegram::membership::join(state, id, name).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            if id.starts_with("twitch:") {
                let Some(channel) = backend::twitch::connect::normalise_login(name) else {
                    return (None, Some(format!("\"{name}\" is not a Twitch channel")));
                };
                let Some(sender) = state.runtime.twitch_sender(id) else {
                    return (None, Some("that Twitch account is not connected".to_string()));
                };
                let (reply, answer) = tokio::sync::oneshot::channel();
                if sender.send(backend::twitch::Command::Join(channel, Some(reply))).is_err() {
                    return (None, Some("that Twitch account is not connected".to_string()));
                }
                return match tokio::time::timeout(std::time::Duration::from_secs(60), answer).await {
                    Ok(Ok(Ok(()))) => (Some(ok_node()), None),
                    Ok(Ok(Err(e))) => (None, Some(e)),
                    Ok(Err(_)) => (None, Some("the Twitch connection dropped before the channel opened".to_string())),
                    Err(_) => (None, Some("Twitch took too long to answer for that channel".to_string())),
                };
            }
            match state.runtime.irc_sender(id) {
                None => (None, Some("join failed (account not connected?)".to_string())),
                Some(sender) => match backend::irc::join::join(state, id, &sender, name) {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
            }
        }

        // "I am writing something." Discord and Matrix both carry it; IRC
        // and Sneedchat have no such notion, so this is quietly a no-op
        // there for the same reason markBufferRead is.
        //
        // Failure is swallowed rather than reported. A typing indicator that
        // did not arrive is not worth interrupting somebody mid-sentence
        // over, and this is called repeatedly while they write.
        "sendTyping" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("sendTyping requires \"bufferId\"".to_string()));
            };
            // Matrix can say "stopped", Discord cannot - it only expires.
            let typing = params.get("typing").and_then(|v| v.as_bool()).unwrap_or(true);
            match state.runtime.get_buffer(buffer_id) {
                Some(buffer) if buffer.account_id.starts_with("discord:") => {
                    if typing {
                        if let Some(cfg) = state.accounts.get_discord(&buffer.account_id) {
                            if let Err(e) = backend::discord::send_typing(state, buffer_id, &cfg.token).await {
                                tracing::debug!("sendTyping: {e}");
                            }
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("matrix:") => {
                    if let Some(room_id) = state.runtime.get_matrix_room(&buffer.id) {
                        if let Err(e) = backend::matrix::send_typing(state, &buffer.account_id, &room_id, typing).await {
                            tracing::debug!("sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("steam:") => {
                    // Steam has no "stopped"; it lapses by itself.
                    if typing {
                        if let (Some(link), Some(friend)) = (state.runtime.steam_link(&buffer.account_id), buffer.remote_id.as_deref()) {
                            backend::steam::chat::send_typing(&link, friend);
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("xmpp:") => {
                    if let Err(e) = backend::xmpp::send::typing(state, &buffer, typing).await {
                        tracing::debug!("sendTyping: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("stoat:") => {
                    // It lapses by itself, so only "typing" is said.
                    if typing {
                        if let Err(e) = backend::stoat::send::typing(state, &buffer) {
                            tracing::debug!("sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("fluxer:") => {
                    if typing {
                        if let Err(e) = backend::fluxer::send::typing(state, &buffer).await {
                            tracing::debug!("sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("mattermost:") => {
                    if typing {
                        if let Err(e) = backend::mattermost::send::typing(state, &buffer, p_str_opt(params, "threadId")) {
                            tracing::debug!("sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("slack:") => {
                    if typing {
                        if let Err(e) = backend::slack::send::typing(state, &buffer, p_str_opt(params, "threadId")) {
                            tracing::debug!("sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("googlechat:") => {
                    if let Err(e) = backend::googlechat::send::typing(state, &buffer, p_str_opt(params, "threadId"), typing).await {
                        tracing::debug!("googlechat sendTyping: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("rocketchat:") => {
                    if let Some(handle) = state.runtime.rocketchat_handle(&buffer.account_id) {
                        if let Err(e) = backend::rocketchat::send::send_typing(&handle, &buffer, typing) {
                            tracing::debug!("rocketchat sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("signal:") => {
                    if let Err(e) = backend::signal::send::typing(state, &buffer, typing) {
                        tracing::debug!("sendTyping: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("telegram:") => {
                    // It lapses by itself, so only "typing" is said.
                    if typing {
                        if let Err(e) = backend::telegram::send::typing(state, &buffer).await {
                            tracing::debug!("sendTyping: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                // IRC says it with a client-only tag on an empty TAGMSG,
                // and says nothing at all where the server has no
                // message-tags to carry one - see send_typing.
                Some(buffer) if crate::model::service_of(&buffer.account_id) == "irc" => {
                    backend::irc::send_typing(state, &buffer.account_id, &buffer.name, typing);
                    (Some(ok_node()), None)
                }
                _ => (Some(ok_node()), None),
            }
        }

        // "I have read this." Only Discord has anywhere to put it - IRC and
        // Sneedchat have no read state at all, and Matrix's receipts are
        // their own piece of work - so this is quietly a no-op elsewhere
        // rather than an error, letting a client call it on every buffer it
        // opens without first asking what protocol it is.
        // A thread, read whole. Matrix is the only protocol here with the
        // idea; anything else answers with whatever is already stored, which
        // for a plain reply chain is just the message being pointed at.
        // The public room directory - Element's room explorer. Optionally
        // somebody else's directory, which is how a room on a server this
        // account has never touched is found at all.
        // Directories worth adding to a room search, for a client that wants
        // to offer them. Needs no account: it is a list, not a question.
        "suggestedMatrixDirectories" => (Some(backend::matrix::suggested_directories()), None),

        "searchMatrixRooms" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("searchMatrixRooms requires \"accountId\"".to_string()));
            };
            let query = p_str_opt(params, "query").unwrap_or("");
            // Extra homeservers to ask beyond the ones the daemon works out
            // for itself. A list, because the whole point is that the answers
            // are merged rather than looked at one server at a time.
            let servers: Vec<String> = params
                .get("servers")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            // Paging is per server: each has its own place in its own
            // directory, so one token could not describe where the merged
            // list had got to.
            let since = params.get("since").and_then(|v| v.as_object()).cloned().unwrap_or_default();
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(30) as u32;
            match backend::matrix::search_public_rooms(state, account_id, query, &servers, &since, limit).await {
                Ok(result) => (Some(result), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Who somebody is. Answered as a `profile` event rather than as this
        // call's own reply: IRC's answer is several numerics ending in one
        // that says the reply is over, and everything else needs a request
        // over the network that this daemon must not sit on (see rpc/mod.rs).
        //
        // What comes back immediately is the little that is known without
        // asking anyone - the name, and that a question is outstanding - so
        // the card opens filled in rather than blank.
        // Who and what can be tagged here, beyond the member list the client
        // already has: Discord's mentionable roles. Empty for every service
        // without the idea, so a client can ask unconditionally.
        // Muting a room for the account rather than for this window. Matrix
        // keeps it server-side, so a room quietened here is quiet on a phone
        // too - which is what somebody means by muting a room.
        // The article a Telegram link preview carries, as a document for a window of its own.
        "telegramInstantView" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some("telegramInstantView requires a Telegram \"bufferId\"".to_string()));
            };
            match backend::telegram::instant::article(state, &buffer, p_str(params, "messageId", "")).await {
                Ok(article) => (Some(serde_json::json!({ "title": article.title, "url": article.url, "html": article.html })), None),
                Err(e) => (None, Some(e)),
            }
        }

        // How much a conversation may interrupt: default, all, mentions or mute.
        // Set on the account where the service keeps it there (Matrix, Discord,
        // Stoat, Steam, Telegram), so it is quiet on a phone as well and a
        // change made on one arrives here - and kept by the daemon otherwise.
        "setNotifyLevel" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)) else {
                return (None, Some("setNotifyLevel requires a known \"bufferId\"".to_string()));
            };
            let Some(level) = p_str_opt(params, "level").and_then(crate::notify::NotifyLevel::parse) else {
                return (None, Some("setNotifyLevel requires \"level\": default, all, mentions, direct or mute".to_string()));
            };
            match crate::notify::set_level(state, &buffer, level).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "listMentionRoles" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listMentionRoles requires \"bufferId\"".to_string()));
            };
            let roles = state
                .runtime
                .get_buffer(buffer_id)
                .filter(|b| b.account_id.starts_with("discord:"))
                .and_then(|b| b.group_id)
                .and_then(|g| g.rsplit_once("guild:").map(|(_, id)| id.to_string()))
                .map(|guild| state.runtime.discord_mentionable_roles(&guild))
                .unwrap_or_default();
            (Some(serde_json::json!({ "roles": roles })), None)
        }

        "requestProfile" => {
            let (Some(buffer_id), Some(who)) = (p_str_opt(params, "bufferId"), p_str_opt(params, "nick")) else {
                return (None, Some("requestProfile requires \"bufferId\" and \"nick\"".to_string()));
            };
            let user_id = p_str_opt(params, "userId").unwrap_or(who).to_string();
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let account_id = buffer.account_id.clone();
            let service = crate::model::service_of(&account_id).to_string();
            let (who, buffer_id) = (who.to_string(), buffer_id.to_string());
            // Built before the lookup is handed to a task, since that task
            // takes the name with it.
            let opening = crate::profile::pending(crate::model::service_of(&account_id), &account_id, &who);

            // IRC asks by sending a command; its answer arrives through the
            // same numerics /whois has always used.
            if service == "irc" {
                match state.runtime.irc_sender(&account_id) {
                    Some(sender) => {
                        state.runtime.begin_irc_whois(&account_id, &who);
                        let line = format!("WHOIS {who}");
                        if let Ok(message) = line.parse::<irc::proto::Message>() {
                            let _ = sender.send(message);
                        }
                    }
                    None => return (None, Some("not connected".to_string())),
                }
            } else {
                let state = state.clone();
                tokio::spawn(async move {
                    let profile = match service.as_str() {
                        "matrix" => backend::matrix::profile(&state, &account_id, &buffer_id, &user_id).await,
                        "discord" => backend::discord::profile(&state, &account_id, &buffer_id, &user_id, &who).await,
                        "kick" => backend::kick::profile(&state, &account_id, &buffer_id, &who).await,
                        "sneedchat" => backend::sneedchat::profile(&state, &account_id, &buffer_id, &who),
                        "steam" => backend::steam::profile::build(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "telegram" => backend::telegram::profile::build(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "stoat" => backend::stoat::profile::build(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "fluxer" => backend::fluxer::profile::build(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "mattermost" => backend::mattermost::people::profile(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "googlechat" => backend::googlechat::people::profile(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "slack" => backend::slack::people::profile(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "signal" => backend::signal::profile::build(&state, &account_id, &buffer_id, &who, &user_id).await,
                        "xmpp" => backend::xmpp::pep::profile(&state, &account_id, &buffer_id, &who, &user_id).await,
                        // A service with nothing to add still answers, so the
                        // card stops waiting and shows the name.
                        other => {
                            let mut bare = crate::profile::pending(other, &account_id, &who);
                            bare["pending"] = serde_json::json!(false);
                            bare
                        }
                    };
                    crate::profile::emit(&state, profile);
                });
            }

            (Some(opening), None)
        }

        "fetchThread" => {
            let (Some(buffer_id), Some(root_id)) = (p_str_opt(params, "bufferId"), p_str_opt(params, "rootId")) else {
                return (None, Some("fetchThread requires \"bufferId\" and \"rootId\"".to_string()));
            };
            let account_id = state.runtime.get_buffer(buffer_id).map(|b| b.account_id).unwrap_or_default();
            let messages = if account_id.starts_with("matrix:") {
                match backend::matrix::fetch_thread(state, &account_id, buffer_id, root_id).await {
                    Ok(messages) => messages,
                    Err(e) => return (None, Some(format!("{e:#}"))),
                }
            } else if let Some(handle) = state.runtime.mattermost_handle(&account_id).filter(|_| account_id.starts_with("mattermost:")) {
                let Some(buffer) = state.runtime.get_buffer(buffer_id) else { return (None, Some("no such conversation".to_string())) };
                return match backend::mattermost::messages::thread(state, &handle, &buffer, root_id).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            } else if let Some(handle) = state.runtime.slack_handle(&account_id).filter(|_| account_id.starts_with("slack:")) {
                let Some(buffer) = state.runtime.get_buffer(buffer_id) else { return (None, Some("no such conversation".to_string())) };
                return match backend::slack::messages::thread(state, &handle, &buffer, root_id).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            } else if let Some(handle) = state.runtime.googlechat_handle(&account_id).filter(|_| account_id.starts_with("googlechat:")) {
                let Some(buffer) = state.runtime.get_buffer(buffer_id) else { return (None, Some("no such conversation".to_string())) };
                return match backend::googlechat::messages::fetch_thread(state, &handle, &buffer, root_id).await {
                    Ok(messages) => (Some(serde_json::json!({ "messages": messages })), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            } else if account_id.starts_with("telegram:") {
                let Some(buffer) = state.runtime.get_buffer(buffer_id) else { return (None, Some("no such conversation".to_string())) };
                return match backend::telegram::threads::fetch(state, &buffer, root_id).await {
                    Ok(messages) => (Some(serde_json::json!({ "messages": messages })), None),
                    Err(e) => (None, Some(e)),
                };
            } else {
                state.store.thread_messages(buffer_id, root_id).unwrap_or_default()
            };
            (Some(serde_json::json!({ "messages": messages })), None)
        }

        // Deliberately leaving a room unread, which reading it is the only
        // way to undo here. Matrix only: it is the one service in moho with an
        // account-level place to put the mark, so it follows somebody between
        // their clients rather than being a note this window keeps to itself.
        "setMatrixMarkedUnread" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("setMatrixMarkedUnread requires \"bufferId\"".to_string()));
            };
            let unread = params.get("unread").and_then(Value::as_bool).unwrap_or(true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            match backend::matrix::receipts::set_marked_unread(state, &buffer.account_id, buffer_id, unread).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "markBufferRead" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("markBufferRead requires \"bufferId\"".to_string()));
            };
            match state.runtime.get_buffer(buffer_id) {
                Some(buffer) if buffer.account_id.starts_with("discord:") => match state.accounts.get_discord(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::discord::ack_read(state, buffer_id, &cfg.token).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                // Matrix has read markers and they were never sent, so a room
                // read here stayed bold everywhere else. Best-effort: failing
                // to say a room has been read must not make reading it look
                // like an error.
                Some(buffer) if buffer.account_id.starts_with("matrix:") => {
                    // Absent means yes: a client that has not been taught
                    // about the privacy toggle should behave as it did
                    // before there was one.
                    let publicly = params.get("public").and_then(|v| v.as_bool()).unwrap_or(true);
                    if let Err(e) = backend::matrix::mark_read(state, &buffer.account_id, buffer_id, publicly).await {
                        tracing::debug!("matrix read markers: {e:#}");
                    }
                    (Some(ok_node()), None)
                }
                // XMPP tells the other side with a chat marker.
                Some(buffer) if buffer.account_id.starts_with("xmpp:") => {
                    if let Err(e) = backend::xmpp::send::mark_read(state, &buffer).await {
                        tracing::debug!("xmpp marker: {e}");
                    }
                    (Some(ok_node()), None)
                }
                // Stoat keeps one too.
                Some(buffer) if buffer.account_id.starts_with("stoat:") => {
                    if let Err(e) = backend::stoat::send::mark_read(state, &buffer).await {
                        tracing::debug!("stoat read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                // Sneedchat keeps one for each private conversation.
                Some(buffer) if buffer.account_id.starts_with("sneedchat:") => {
                    backend::sneedchat::mark_read(&buffer.account_id, &buffer.name);
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("fluxer:") => {
                    if let Err(e) = backend::fluxer::send::mark_read(state, &buffer).await {
                        tracing::debug!("fluxer read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("mattermost:") => {
                    if let Err(e) = backend::mattermost::send::mark_read(state, &buffer).await {
                        tracing::debug!("mattermost read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("slack:") => {
                    if let Err(e) = backend::slack::send::mark_read(state, &buffer).await {
                        tracing::debug!("slack read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("googlechat:") => {
                    if let Err(e) = backend::googlechat::send::mark_read(state, &buffer).await {
                        tracing::debug!("googlechat read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("rocketchat:") => {
                    if let Some(handle) = state.runtime.rocketchat_handle(&buffer.account_id) {
                        if let Err(e) = backend::rocketchat::send::mark_read(state, &handle, &buffer).await {
                            tracing::debug!("rocketchat read position: {e}");
                        }
                    }
                    (Some(ok_node()), None)
                }
                // Telegram keeps a read position for each conversation too, and tells the account's other apps.
                Some(buffer) if buffer.account_id.starts_with("signal:") => {
                    if let Err(e) = backend::signal::send::mark_read(state, &buffer) {
                        tracing::debug!("signal read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                Some(buffer) if buffer.account_id.starts_with("telegram:") => {
                    if let Err(e) = backend::telegram::send::mark_read(state, &buffer).await {
                        tracing::debug!("telegram read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                // Steam keeps a read position for each conversation, and tells
                // every other client of the account when it moves.
                Some(buffer) if buffer.account_id.starts_with("steam:") => {
                    let marked = if backend::steam::chatgroups::is_room(&buffer) { backend::steam::chatgroups::mark_read(state, &buffer) } else { backend::steam::history::mark_read(state, &buffer) };
                    if let Err(e) = marked {
                        tracing::debug!("steam read position: {e}");
                    }
                    (Some(ok_node()), None)
                }
                // IRC keeps a read position too, where the network offers
                // `draft/read-marker` - so a channel read here is read on the
                // phone, which is the whole point of the server holding it.
                Some(buffer) if buffer.account_id.starts_with("irc:") || state.accounts.get_irc(&buffer.account_id).is_some() => {
                    if state.runtime.irc_has_cap(&buffer.account_id, "draft/read-marker") {
                        if let Some(sender) = state.runtime.irc_sender(&buffer.account_id) {
                            let target = buffer.name.clone();
                            let at = params
                                .get("ts")
                                .and_then(|v| v.as_i64())
                                .unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64);
                            // Best-effort, like the Matrix one above: failing
                            // to say a channel has been read must not make
                            // reading it look like an error.
                            if let Err(e) = backend::irc::drafts::mark_read(&sender, &target, at) {
                                tracing::debug!("irc read marker: {e:#}");
                            }
                        }
                    }
                    (Some(ok_node()), None)
                }
                _ => (Some(ok_node()), None),
            }
        }

        // What a server wants agreed to before it will let this account
        // speak, and agreeing to it. Two calls rather than one so the rules
        // can be read before they are accepted - agreeing to something
        // unseen is not agreement.
        "getDiscordMemberVerification" | "acceptDiscordMemberVerification" => {
            let (account_id, guild_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId")) {
                (Some(a), Some(g)) => (a, g),
                _ => return (None, Some(format!("{method} requires \"accountId\" and \"guildId\""))),
            };
            if method == "getDiscordMemberVerification" {
                match backend::discord::member_verification(state, account_id, guild_id).await {
                    Ok(form) => (Some(form), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            } else {
                let answers: Vec<Value> = params.get("responses").and_then(|v| v.as_array()).cloned().unwrap_or_default();
                match backend::discord::accept_member_verification(state, account_id, guild_id, &answers).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
        }

        "openDiscordDm" => {
            let (account_id, user_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) {
                (Some(a), Some(u)) => (a, u),
                _ => return (None, Some("openDiscordDm requires \"accountId\" and \"userId\"".to_string())),
            };
            match backend::discord::open_dm(state, account_id, user_id).await {
                Ok(buffer_id) => (Some(serde_json::json!({ "bufferId": buffer_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A conversation with several people at once. Separate from
        // openDiscordDm rather than folded into it, because the two mean
        // different things to Discord: one id reuses the DM you already have
        // with that person, while a list always makes a new group. A caller
        // that could not tell them apart would quietly create a duplicate
        // conversation every time it opened a one-to-one.
        // Fluxer's groups answer to Discord's calls, which the window already makes for a group of friends.
        "openDiscordGroupDm" | "addToDiscordGroupDm" | "removeFromDiscordGroupDm" if p_str_opt(params, "accountId").is_some_and(|a| a.starts_with("fluxer:")) => {
            let account_id = p_str(params, "accountId", "");
            let Some(handle) = state.runtime.fluxer_handle(account_id) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            if method == "openDiscordGroupDm" {
                let users: Vec<String> = params.get("userIds").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
                return match backend::fluxer::people::create_group(state, &handle, &users).await {
                    Ok(buffer_id) => (Some(serde_json::json!({ "bufferId": buffer_id })), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            let (Some(channel), Some(user)) = (p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).and_then(|b| b.remote_id), p_str_opt(params, "userId")) else {
                return (None, Some(format!("{method} requires a known \"bufferId\" and \"userId\"")));
            };
            match backend::fluxer::people::group_member(&handle, &channel, user, method == "addToDiscordGroupDm").await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A Fluxer community made by this account, or deleted by it (which Fluxer asks a password or a code for).
        "createFluxerGuild" => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.fluxer_handle(a)) else {
                return (None, Some("createFluxerGuild requires a connected Fluxer \"accountId\"".to_string()));
            };
            match backend::fluxer::people::create_guild(&handle, p_str(params, "name", "")).await {
                Ok(guild) => {
                    // Its first text channel, to open.
                    let first = {
                        let world = handle.world.lock().unwrap_or_else(|e| e.into_inner());
                        let mut text: Vec<_> = world.channels.values().filter(|c| c.guild.as_deref() == Some(guild.as_str()) && c.kind == backend::fluxer::world::Kind::Text).map(|c| (c.position, c.id.clone())).collect();
                        text.sort();
                        text.first().map(|(_, id)| id.clone())
                    };
                    let buffer = first.and_then(|c| backend::fluxer::messages::buffer_of(state, &handle.account_id, &c)).map(|b| b.id);
                    (Some(serde_json::json!({ "groupId": backend::fluxer::events::rail_id(&handle.account_id, &guild), "bufferId": buffer })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }
        "deleteFluxerGuild" => {
            let Some((account_id, guild)) = p_str_opt(params, "groupId").and_then(|g| g.split_once("|guild:")) else {
                return (None, Some("deleteFluxerGuild requires a community's \"groupId\"".to_string()));
            };
            let Some(handle) = state.runtime.fluxer_handle(account_id) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            match backend::fluxer::people::delete_guild(state, &handle, guild, p_str_opt(params, "password"), p_str_opt(params, "code")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Links to a community or a group that somebody sent this account, waiting in the invitations tile.
        "fluxerInviteOffers" | "answerFluxerInvite" => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.fluxer_handle(a)) else {
                return (None, Some(format!("{method} requires a connected Fluxer \"accountId\"")));
            };
            if method == "fluxerInviteOffers" {
                return (Some(backend::fluxer::invites::offers(&handle)), None);
            }
            let Some(code) = p_str_opt(params, "code") else {
                return (None, Some("answerFluxerInvite requires \"code\"".to_string()));
            };
            match backend::fluxer::invites::answer(state, &handle, code, p_bool(params, "accept", false)).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "openDiscordGroupDm" => {
            let account_id = match p_str_opt(params, "accountId") {
                Some(a) => a,
                None => return (None, Some("openDiscordGroupDm requires \"accountId\"".to_string())),
            };
            let user_ids: Vec<String> = params
                .get("userIds")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            match backend::discord::open_dm_with(state, account_id, &user_ids).await {
                Ok(buffer_id) => (Some(serde_json::json!({ "bufferId": buffer_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Recording somebody speaking, and sending it as the thing Discord
        // calls a voice message rather than as a sound file.
        //
        // Three calls rather than one because it is three moments: a person
        // starts talking, then decides whether what they said is worth
        // sending. The microphone is process-wide - there is one - so none of
        // these take an account.
        "startVoiceMessage" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("startVoiceMessage requires \"bufferId\"".to_string()));
            };
            if state.runtime.get_buffer(buffer_id).is_none() {
                return (None, Some("no such buffer".to_string()));
            }
            // The device the calls settings already chose, so there is not a
            // second answer to "which microphone" to get wrong.
            let device = state.voice_prefs.get().input;
            match crate::voicenote::start(buffer_id, device.as_deref().filter(|d| !d.is_empty())) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // How long it has been running and whether the microphone is hearing
        // anything - polled by the window rather than pushed, because it is
        // only wanted while somebody is watching a timer.
        "voiceMessageProgress" => match crate::voicenote::progress() {
            None => (Some(serde_json::json!({ "recording": false })), None),
            Some(p) => (
                Some(serde_json::json!({
                    "recording": true,
                    "bufferId": p.buffer_id,
                    "seconds": p.seconds,
                    "level": p.level,
                })),
                None,
            ),
        },

        "cancelVoiceMessage" => (Some(serde_json::json!({ "wasRecording": crate::voicenote::cancel() })), None),

        "sendVoiceMessage" => {
            let finished = match crate::voicenote::finish() {
                Ok(f) => f,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            let Some(buffer) = state.runtime.get_buffer(&finished.buffer_id) else {
                let _ = std::fs::remove_file(&finished.path);
                return (None, Some("the conversation this was recorded for is gone".to_string()));
            };
            // Whichever service the conversation belongs to. The recording
            // itself knows nothing about either - it is a microphone and some
            // samples - and the two services want the same thing said
            // differently: a flag and base64 bytes on Discord, an MSC3245
            // marker and integers on Matrix.
            let result = if let Some(cfg) = state.accounts.get_discord(&buffer.account_id) {
                backend::discord::send_voice_message(
                    state,
                    &finished.buffer_id,
                    &cfg.token,
                    &finished.path,
                    finished.duration_secs,
                    &finished.waveform,
                )
                .await
            } else if buffer.account_id.starts_with("telegram:") {
                backend::telegram::send::send_voice(state, &buffer, &finished.path, finished.duration_secs).await.map_err(|e| anyhow::anyhow!(e))
            } else if buffer.account_id.starts_with("signal:") {
                // An Ogg Opus file marked as a voice note, as the attachment's flag says on Signal.
                let path = finished.path.to_string_lossy().to_string();
                backend::signal::send::voice_message(state, &buffer, &path).await.map_err(|e| anyhow::anyhow!(e))
            } else if buffer.account_id.starts_with("slack:") {
                // An Ogg Opus file shared in the conversation: Slack plays an audio file where it is (its own clips are
                // files of the same kind).
                let path = finished.path.to_string_lossy().to_string();
                backend::slack::send::send_files(state, &buffer, "", &[(path, false)], None, None).await.map_err(|e| anyhow::anyhow!(e))
            } else if buffer.account_id.starts_with("xmpp:") {
                // An Ogg Opus file over HTTP Upload that says how long it is: what XMPP clients play as a voice message.
                let path = finished.path.to_string_lossy().to_string();
                backend::xmpp::send::send_files(state, &buffer, "", &[(path, false)], None, None, Some(finished.duration_secs)).await.map_err(|e| anyhow::anyhow!(e))
            } else if let Some(cfg) = state.accounts.get_matrix(&buffer.account_id) {
                backend::matrix::send_voice_message(
                    state,
                    &buffer.account_id,
                    &finished.buffer_id,
                    &cfg.access_token,
                    &finished.path,
                    finished.duration_secs,
                    &finished.waveform_bytes,
                )
                .await
            } else {
                let _ = std::fs::remove_file(&finished.path);
                return (None, Some("this service has no voice messages".to_string()));
            };
            // Sent or not, the recording has served its purpose on disk.
            let _ = std::fs::remove_file(&finished.path);
            match result {
                Ok(()) => (
                    Some(serde_json::json!({ "durationSecs": finished.duration_secs })),
                    None,
                ),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "addToDiscordGroupDm" | "removeFromDiscordGroupDm" => {
            let (account_id, buffer_id, user_id) = match (
                p_str_opt(params, "accountId"),
                p_str_opt(params, "bufferId"),
                p_str_opt(params, "userId"),
            ) {
                (Some(a), Some(b), Some(u)) => (a, b, u),
                _ => {
                    return (
                        None,
                        Some(format!("{method} requires \"accountId\", \"bufferId\" and \"userId\"")),
                    )
                }
            };
            let channel_id = match state.runtime.get_discord_channel(buffer_id) {
                Some(c) => c,
                None => return (None, Some("that conversation is not a Discord channel".to_string())),
            };
            let result = if method == "addToDiscordGroupDm" {
                backend::discord::add_to_group_dm(state, account_id, &channel_id, user_id).await
            } else {
                backend::discord::remove_from_group_dm(state, account_id, &channel_id, user_id).await
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Synchronous read of the in-memory snapshot built at READY and kept
        // current by PRESENCE_UPDATE (see backend/discord/presence.rs) - no network
        // round trip needed here, unlike listMatrixDevices.
        "listDiscordFriends" => match p_str_opt(params, "accountId") {
            None => (None, Some("listDiscordFriends requires \"accountId\"".to_string())),
            Some(account_id) => (Some(serde_json::json!(state.runtime.get_discord_friends(account_id))), None),
        },

        // Answering a request somebody sent, or taking back one this account
        // sent. Both are the same pair of calls to Discord; which of the
        // three states you were in decides what it means.
        "answerDiscordFriendRequest" => {
            let (account_id, user_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) {
                (Some(a), Some(u)) => (a, u),
                _ => return (None, Some("answerDiscordFriendRequest requires \"accountId\" and \"userId\"".to_string())),
            };
            let accept = params.get("accept").and_then(|v| v.as_bool()).unwrap_or(false);
            match backend::discord::answer_friend_request(state, account_id, user_id, accept).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // An invite to the conversation on screen, as a link to paste.
        //
        // The options are Discord's own and so are the defaults: a day,
        // unlimited uses, and full membership. Zero means "never" for the
        // expiry and "no limit" for the uses, which is Discord's convention -
        // passed through rather than translated.
        "createDiscordInvite" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("createDiscordInvite requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if !buffer.account_id.starts_with("discord:") {
                return (None, Some("that is not a Discord conversation".to_string()));
            }
            let max_age = params.get("maxAge").and_then(|v| v.as_i64()).unwrap_or(86_400);
            let max_uses = params.get("maxUses").and_then(|v| v.as_i64()).unwrap_or(0);
            let temporary = params.get("temporary").and_then(|v| v.as_bool()).unwrap_or(false);
            match backend::discord::create_invite(state, &buffer.account_id, buffer_id, max_age, max_uses, temporary).await {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Fallback for a Discord attachment link whose signed `ex=`/`is=`/
        // `hm=` query string has expired (see backend/discord/media.rs's
        // message_link doc comment for why this backend can't just
        // silently re-sign one the way a real client does) - opens the
        // real message in an actual Discord client/web session instead,
        // which always has a valid signature of its own.
        "getDiscordMessageLink" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("getDiscordMessageLink requires \"bufferId\" and \"messageId\"".to_string())),
            };
            let Some(channel_id) = state.runtime.get_discord_channel(buffer_id) else {
                return (None, Some("no known Discord channel for this buffer".to_string()));
            };
            let guild_id = state.runtime.get_discord_guild(buffer_id);
            let url = backend::discord::message_link(&channel_id, guild_id.as_deref(), message_id);
            (Some(serde_json::json!({ "url": url })), None)
        }

        // Ask Discord for the message again so its attachment links come
        // back freshly signed - the links expire about a day after they are
        // issued, and the dedicated refresh endpoint refuses user tokens.
        "refreshDiscordAttachments" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("refreshDiscordAttachments requires \"bufferId\" and \"messageId\"".to_string())),
            };
            match backend::discord::refresh_attachments(state, buffer_id, message_id).await {
                Ok(attachments) => (Some(serde_json::json!({ "attachments": attachments })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Re-signs the attachment links of messages the window could not
        // show, batched with any re-sign already running for the buffer. The
        // fresh links arrive as messageUpdated.
        // What each kind of stored thing takes on disk, for Settings.
        "storageUsage" => (Some(crate::media_cache::usage().await), None),

        // Empties one of the groups storageUsage reports.
        "clearStorage" => {
            let Some(group) = p_str_opt(params, "group") else {
                return (None, Some("clearStorage requires \"group\"".to_string()));
            };
            match crate::media_cache::clear(state, group).await {
                Ok(()) => (Some(crate::media_cache::usage().await), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A cached file the window could not load - expired, cleared or
        // swept - fetched again from where it came from. See media_cache.rs.
        "restoreMedia" => {
            let Some(path) = p_str_opt(params, "path") else {
                return (None, Some("restoreMedia requires \"path\"".to_string()));
            };
            match crate::media_cache::restore(state, path, p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")).await {
                Ok(path) => (Some(serde_json::json!({ "path": path })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "resignDiscordAttachments" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("resignDiscordAttachments requires \"bufferId\"".to_string()));
            };
            let ids: Vec<String> = params
                .get("messageIds")
                .and_then(|v| v.as_array())
                .map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            backend::discord::resign_messages(state.clone(), buffer_id.to_string(), ids);
            (Some(ok_node()), None)
        }

        // Repairs scrollback by re-reading recent history and storing only
        // what is missing. With no "bufferId" it sweeps every Discord buffer,
        // which is the useful shape after a storage bug: the messages that
        // went missing are by definition ones nobody knows to go looking for.
        "refillDiscordHistory" => {
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as u32;
            let targets: Vec<String> = match p_str_opt(params, "bufferId") {
                Some(b) => vec![b.to_string()],
                None => state
                    .runtime
                    .list_buffers()
                    .into_iter()
                    .filter(|b| state.runtime.get_discord_channel(&b.id).is_some())
                    .map(|b| b.id)
                    .collect(),
            };

            let mut recovered = 0usize;
            let mut scanned = 0usize;
            let mut failed = 0usize;
            for (i, buffer_id) in targets.iter().enumerate() {
                // Space the requests out; a sweep is dozens of calls against
                // one token and there is no hurry about it.
                if i > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
                match backend::discord::refill_history(state, buffer_id, limit).await {
                    Ok(n) => {
                        scanned += 1;
                        recovered += n;
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::debug!("discord: refilling {buffer_id}: {e}");
                    }
                }
            }
            (
                Some(serde_json::json!({ "scanned": scanned, "recovered": recovered, "failed": failed })),
                None,
            )
        }

        // Sets how this account presents itself: online or idle.
        //
        // Applied to whichever protocol the account belongs to, and recorded
        // either way so a reconnect carries it. Sneedchat has no presence
        // concept at all, so it reports that rather than silently accepting.
        "setAccountStatus" => {
            let (account_id, status) = match (p_str_opt(params, "accountId"), p_str_opt(params, "status")) {
                (Some(a), Some(s)) => (a, s),
                _ => return (None, Some("setAccountStatus requires \"accountId\" and \"status\"".to_string())),
            };
            // Four rather than two. Do-not-disturb and invisible are what
            // people actually want from a client that is not the service's
            // own - invisible in particular is how you read a server without
            // being counted as present - and both are ordinary statuses to
            // Discord rather than a disconnection.
            //
            // Every service is told whatever it can make of them: Matrix has
            // no such distinction and maps them itself.
            if !matches!(status, "online" | "idle" | "focus" | "dnd" | "invisible") {
                return (None, Some("status must be online, idle, focus, dnd or invisible".to_string()));
            }
            // What the service has no such state for is left alone: nothing is
            // recorded and nothing is sent, so an account stays what it was.
            // Matrix has no idle and answers an idle request by saying nothing
            // of the kind; Kick and Sneedchat have no status at all.
            if !crate::model::status_supported(account_id, status) {
                return (Some(serde_json::json!({ "ok": true, "applied": false, "ignored": true })), None);
            }
            // Recorded before it is applied: a status set while disconnected
            // still has to survive to the next connection.
            state.runtime.set_account_status(account_id, status);
            // What is said beside it, where the account has anywhere to say
            // it. Present means set it (empty clears); absent means leave it.
            let text = params.get("statusText").and_then(|v| v.as_str()).map(|t| t.trim().chars().take(128).collect::<String>());
            if let Some(text) = &text {
                state.runtime.set_account_status_text(account_id, text);
            }

            let applied = if state.accounts.get_discord(account_id).is_some() {
                backend::discord::apply_status(state, account_id, status, text.as_deref()).await
            } else if let Some(config) = state.accounts.get_matrix(account_id) {
                match backend::matrix::apply_status(state, &config, status).await {
                    Ok(()) => true,
                    Err(e) => return (None, Some(format!("{e:#}"))),
                }
            } else if state.accounts.get_steam(account_id).is_some() {
                // A choice, as against stepping away: Steam keeps the two apart.
                backend::steam::apply_status(state, account_id, status, true)
            } else if let Some(handle) = state.runtime.xmpp_handle(account_id).filter(|_| account_id.starts_with("xmpp:")) {
                let show = match status {
                    "idle" => "away",
                    "dnd" => "dnd",
                    _ => "online",
                };
                let words = text.clone().unwrap_or_else(|| state.runtime.account_status_text(account_id));
                backend::xmpp::roster::set_own(&handle, show, &words).await;
                true
            } else if let Some(handle) = state.runtime.stoat_handle(account_id).filter(|_| account_id.starts_with("stoat:")) {
                backend::stoat::own::apply_status(&handle, status, text.as_deref()).await
            } else if let Some(handle) = state.runtime.fluxer_handle(account_id).filter(|_| account_id.starts_with("fluxer:")) {
                backend::fluxer::own::apply_status(&handle, status, text.as_deref()).await
            } else if let Some(handle) = state.runtime.mattermost_handle(account_id).filter(|_| account_id.starts_with("mattermost:")) {
                match backend::mattermost::people::apply_status(&handle, status, text.as_deref()).await {
                    Ok(()) => true,
                    Err(e) => return (None, Some(format!("{e:#}"))),
                }
            } else if let Some(handle) = state.runtime.slack_handle(account_id).filter(|_| account_id.starts_with("slack:")) {
                match backend::slack::people::apply_status(state, &handle, status, text.as_deref()).await {
                    Ok(()) => true,
                    Err(e) => return (None, Some(format!("{e:#}"))),
                }
            } else if let Some(handle) = state.runtime.rocketchat_handle(account_id).filter(|_| account_id.starts_with("rocketchat:")) {
                backend::rocketchat::profile::set_status(&handle, status, text.as_deref()).await.is_ok()
            } else if let Some(handle) = state.runtime.googlechat_handle(account_id).filter(|_| account_id.starts_with("googlechat:")) {
                match backend::googlechat::people::apply_status(&handle, status, text.as_deref()).await {
                    Ok(()) => true,
                    Err(e) => return (None, Some(e)),
                }
            } else if account_id.starts_with("telegram:") {
                // Online or not, which is all Telegram shows; recorded above for the next connection either way.
                backend::telegram::account::presence_changed(state, account_id)
            } else if let Some(sender) = state.runtime.irc_sender(account_id) {
                // IRC has only away and back.
                let result = match status {
                    // Do not disturb is moho's own switch for its notifications:
                    // to the network it is still online, and not away.
                    "online" | "dnd" => sender.send(irc::proto::Command::AWAY(None)),
                    _ => sender.send(irc::proto::Command::AWAY(Some("Idle".to_string()))),
                };
                result.is_ok()
            } else {
                false
            };

            (Some(serde_json::json!({ "ok": true, "applied": applied })), None)
        }

        // GIFs to browse: what is trending, or what matches a search. Requires an
        // explicit connected Discord account so searches never borrow another
        // identity or a disconnected account (D19).
        "listGifs" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("listGifs requires \"accountId\"".to_string()));
            };
            let query = p_str_opt(params, "query").unwrap_or("");
            match backend::discord::list_gifs(state, account_id, query).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The person has stepped away from the machine, or come back.
        //
        // Said once by whoever watches for it - the window, which can see how
        // long it has been since anything was touched - and applied here, where
        // the accounts and what each was set to are known. Only an account that
        // is online is moved to idle and back; anything somebody chose is theirs
        // until they change it (see Runtime::auto_idle_applies).
        "setUserIdle" => {
            let idle = params.get("idle").and_then(|v| v.as_bool()).unwrap_or(false);
            if !state.runtime.set_user_idle(idle) {
                return (Some(ok_node()), None);
            }
            let mut changed = Vec::new();
            for account in state.runtime.list_accounts(state) {
                let id = account.id.as_str();
                if !crate::model::status_supported(id, "idle") || state.runtime.account_status(id) != "online" {
                    continue;
                }
                let shown = state.runtime.effective_status(state, id);
                let applied = if state.accounts.get_discord(id).is_some() {
                    backend::discord::apply_session_presence(state, id, &shown)
                } else if state.accounts.get_steam(id).is_some() {
                    backend::steam::apply_status(state, id, &shown, false)
                } else if let Some(handle) = state.runtime.stoat_handle(id).filter(|_| id.starts_with("stoat:")) {
                    let handle = handle.clone();
                    let shown = shown.clone();
                    tokio::spawn(async move { backend::stoat::own::apply_status(&handle, &shown, None).await });
                    true
                } else if let Some(handle) = state.runtime.fluxer_handle(id).filter(|_| id.starts_with("fluxer:")) {
                    let handle = handle.clone();
                    let shown = shown.clone();
                    tokio::spawn(async move { backend::fluxer::own::apply_status(&handle, &shown, None).await });
                    true
                } else if let Some(handle) = state.runtime.mattermost_handle(id).filter(|_| id.starts_with("mattermost:")) {
                    let shown = shown.clone();
                    tokio::spawn(async move {
                        let _ = backend::mattermost::people::apply_status(&handle, &shown, None).await;
                    });
                    true
                } else if let Some(handle) = state.runtime.slack_handle(id).filter(|_| id.starts_with("slack:")) {
                    backend::slack::people::here(state, &handle);
                    true
                } else if id.starts_with("telegram:") {
                    backend::telegram::account::presence_changed(state, id)
                } else if let Some(sender) = state.runtime.irc_sender(id) {
                    let away = if shown == "idle" { Some("Idle".to_string()) } else { None };
                    sender.send(irc::proto::Command::AWAY(away)).is_ok()
                } else {
                    false
                };
                if applied {
                    changed.push(serde_json::json!({ "accountId": id, "status": shown, "autoIdle": shown == "idle" }));
                }
            }
            if !changed.is_empty() {
                state.events.emit("accountStatus", serde_json::json!({ "accounts": changed }));
            }
            (Some(ok_node()), None)
        }

        // Asks for a channel's member list.
        //
        // Separate from subscribe because a client subscribes to every buffer
        // it tracks unread counts for, while a member list belongs to the one
        // channel being looked at. Discord answers these per guild rather
        // than per channel, so asking for several at once makes the replies
        // ambiguous - and it is wasted traffic for channels nobody is reading.
        "requestMemberList" => match p_str_opt(params, "bufferId") {
            None => (None, Some("requestMemberList requires \"bufferId\"".to_string())),
            Some(buffer_id) => {
                // Two services answer this, for the same reason and by
                // different means. Discord sends a member list only for the
                // channel being looked at; IRC could be sent one for every
                // channel on join and asks `no-implicit-names` for it not to
                // be. Either way this is the moment somebody opened the
                // conversation, which is the only moment either wants.
                let asked = match state.runtime.get_buffer(buffer_id) {
                    Some(buffer) if state.accounts.get_irc(&buffer.account_id).is_some() => {
                        if crate::backend::irc::incoming::is_channel(&buffer.name) {
                            backend::irc::who::ask_roster(state, &buffer.account_id, &buffer.name);
                            true
                        } else {
                            false
                        }
                    }
                    Some(buffer) if buffer.account_id.starts_with("stoat:") => match state.runtime.stoat_handle(&buffer.account_id) {
                        Some(handle) => {
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = backend::stoat::members::refresh(&state, &handle, &buffer).await {
                                    tracing::debug!("stoat members: {e}");
                                }
                            });
                            true
                        }
                        None => false,
                    },
                    Some(buffer) if buffer.account_id.starts_with("slack:") => match state.runtime.slack_handle(&buffer.account_id) {
                        Some(handle) => {
                            backend::slack::people::watch_members(state, &handle, &buffer.id);
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = backend::slack::people::refresh_members(&state, &handle, &buffer).await {
                                    tracing::debug!("slack members: {e}");
                                }
                                if let Some(handle) = state.runtime.slack_handle(&buffer.account_id) {
                                    backend::slack::people::subscribe_presence(&state, &handle);
                                }
                            });
                            true
                        }
                        // Opened before it connected: asked for then.
                        None => {
                            backend::slack::people::opened_early(&buffer);
                            false
                        }
                    },
                    Some(buffer) if buffer.account_id.starts_with("mattermost:") => match state.runtime.mattermost_handle(&buffer.account_id) {
                        Some(handle) => {
                            backend::mattermost::people::watch_members(&handle, &buffer.id);
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = backend::mattermost::people::refresh_members(&state, &handle, &buffer).await {
                                    tracing::debug!("mattermost members: {e}");
                                }
                            });
                            true
                        }
                        None => false,
                    },
                    Some(buffer) if buffer.account_id.starts_with("googlechat:") => match state.runtime.googlechat_handle(&buffer.account_id) {
                        Some(handle) => {
                            handle.world().watched = Some(buffer.id.clone());
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = backend::googlechat::people::refresh_members(&state, &handle, &buffer).await {
                                    tracing::debug!("googlechat members: {e}");
                                }
                            });
                            true
                        }
                        None => false,
                    },
                    Some(buffer) if buffer.account_id.starts_with("fluxer:") => match state.runtime.fluxer_handle(&buffer.account_id) {
                        Some(handle) => {
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = backend::fluxer::members::refresh(&state, &handle, &buffer).await {
                                    tracing::debug!("fluxer members: {e}");
                                }
                            });
                            true
                        }
                        None => false,
                    },
                    Some(buffer) if buffer.account_id.starts_with("telegram:") => {
                        let (state, buffer) = (state.clone(), buffer);
                        tokio::spawn(async move {
                            if let Err(e) = backend::telegram::members::refresh(&state, &buffer).await {
                                tracing::debug!("telegram members: {e}");
                            }
                        });
                        true
                    }
                    _ => backend::discord::request_member_list(state, buffer_id),
                };
                (Some(serde_json::json!({ "requested": asked })), None)
            }
        },

        // A guild's voice channels, with how many people are in each.
        //
        // Occupancy is gateway-only - there is no endpoint that reports it -
        // so this reflects what has been seen since connecting.
        // The machine's sound devices.
        //
        // Reported from the daemon because that is where audio is handled -
        // the voice connection and its encoder live here, so the devices do
        // too.
        "listAudioDevices" => match crate::audio::list_devices() {
            Ok(devices) => (Some(serde_json::to_value(devices).unwrap()), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        },

        // Searching one conversation's scrollback. Scoped to a buffer rather
        // than global because that is where the question is asked from - the
        // header of the conversation you are reading.
        "searchMessages" => {
            let (buffer_id, query) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "query")) {
                (Some(b), Some(q)) => (b, q),
                _ => return (None, Some("searchMessages requires \"bufferId\" and \"query\"".to_string())),
            };
            if query.trim().is_empty() {
                return (Some(serde_json::json!([])), None);
            }
            match state.store.search_messages(buffer_id, query.trim(), p_i64(params, "limit", 50)) {
                Ok(messages) => (Some(serde_json::to_value(messages).unwrap()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A copy of this session's room keys, in Element's own encrypted
        // format - the one that does not depend on the homeserver being up.
        "exportMatrixKeys" => {
            let (account_id, path) = match (p_str_opt(params, "accountId"), p_str_opt(params, "path")) {
                (Some(a), Some(p)) => (a, p),
                _ => return (None, Some("exportMatrixKeys requires \"accountId\" and \"path\"".to_string())),
            };
            let Some(session) = state.runtime.get_matrix_machine(account_id) else {
                return (None, Some("account is not connected".to_string()));
            };
            match session.export_room_keys(p_str(params, "passphrase", "")).await {
                Ok((text, count)) => match tokio::fs::write(path, text).await {
                    Ok(()) => (Some(serde_json::json!({ "keys": count, "path": path })), None),
                    Err(e) => (None, Some(format!("could not write the file: {e}"))),
                },
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "importMatrixKeys" => {
            let (account_id, path) = match (p_str_opt(params, "accountId"), p_str_opt(params, "path")) {
                (Some(a), Some(p)) => (a, p),
                _ => return (None, Some("importMatrixKeys requires \"accountId\" and \"path\"".to_string())),
            };
            let Some(session) = state.runtime.get_matrix_machine(account_id) else {
                return (None, Some("account is not connected".to_string()));
            };
            let text = match tokio::fs::read_to_string(path).await {
                Ok(text) => text,
                Err(e) => return (None, Some(format!("could not read the file: {e}"))),
            };
            match session.import_room_keys(&text, p_str(params, "passphrase", "")).await {
                Ok((imported, total)) => {
                    // The messages those keys are for may already be on
                    // screen saying they cannot be read. Importing keys and
                    // leaving them that way is the same failure this was
                    // meant to fix, one step further along.
                    backend::matrix::relock::retry_locked(state, &session, account_id).await;
                    (Some(serde_json::json!({ "imported": imported, "total": total })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What the homeserver says this account is called and looks like -
        // which is a different question from the local rename beside it in
        // the account panel, and the only one anybody else can see.
        "matrixOwnProfile" => match p_str_opt(params, "accountId") {
            None => (None, Some("matrixOwnProfile requires \"accountId\"".to_string())),
            Some(account_id) => match backend::matrix::own_profile(state, account_id).await {
                Ok(mut profile) => {
                    // What this homeserver will let the account change, read
                    // from `/capabilities` on connect. Reported so a field
                    // the server would refuse can be shown as fixed rather
                    // than offered and then rejected - "absent means
                    // permitted", so a server that says nothing changes
                    // nothing here.
                    if let Some(facts) = state.runtime.matrix_server_facts(account_id) {
                        profile["canChangeName"] = serde_json::json!(facts.can_change_displayname);
                        profile["canChangeAvatar"] = serde_json::json!(facts.can_change_avatar);
                        profile["canChangePassword"] = serde_json::json!(facts.can_change_password);
                    }
                    (Some(profile), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            },
        },

        "setMatrixProfileName" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("setMatrixProfileName requires \"accountId\"".to_string()));
            };
            // Refused here rather than by the homeserver, where it can be
            // said in words. A locked-down server answers the attempt with a
            // 403 that reaches somebody as an error about a thing they were
            // invited to do.
            if state.runtime.matrix_server_facts(account_id).is_some_and(|f| !f.can_change_displayname) {
                return (None, Some("this homeserver does not allow changing your display name".to_string()));
            }
            match backend::matrix::set_own_display_name(state, account_id, p_str(params, "name", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "setMatrixProfileAvatar" => {
            let (account_id, path) = match (p_str_opt(params, "accountId"), p_str_opt(params, "path")) {
                (Some(a), Some(p)) => (a, p),
                _ => return (None, Some("setMatrixProfileAvatar requires \"accountId\" and \"path\"".to_string())),
            };
            if state.runtime.matrix_server_facts(account_id).is_some_and(|f| !f.can_change_avatar) {
                return (None, Some("this homeserver does not allow changing your avatar".to_string()));
            }
            match backend::matrix::set_own_avatar(state, account_id, path).await {
                Ok(url) => (Some(serde_json::json!({ "avatarUrl": url })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The account's own profile on Stoat, and changing it. What is not given is left as it is.
        // Fluxer's own profile answers to the same calls, for the same account tools.
        "stoatOwnProfile" | "setStoatProfile" | "setStoatProfileAvatar" if p_str_opt(params, "accountId").is_some_and(|a| a.starts_with("fluxer:")) => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.fluxer_handle(a)) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            let done = match method {
                "stoatOwnProfile" => backend::fluxer::own::get(&handle).await,
                "setStoatProfile" => backend::fluxer::own::set(&handle, p_str_opt(params, "displayName"), p_str_opt(params, "pronouns"), p_str_opt(params, "bio"), p_str_opt(params, "statusText")).await.map(|_| serde_json::json!({ "ok": true })),
                _ => match p_str_opt(params, "path").filter(|p| !p.is_empty()) {
                    Some(path) => backend::fluxer::own::set_avatar(&handle, path).await.map(|url| serde_json::json!({ "avatarUrl": url })),
                    None => backend::fluxer::own::clear_avatar(&handle).await.map(|_| serde_json::json!({ "avatarUrl": null })),
                },
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }
        "stoatOwnProfile" | "setStoatProfile" | "setStoatProfileAvatar" => {
            let Some(handle) = p_str_opt(params, "accountId").filter(|a| a.starts_with("stoat:")).and_then(|a| state.runtime.stoat_handle(a)) else {
                return (None, Some(format!("{method} requires a connected Stoat \"accountId\"")));
            };
            let done = match method {
                "stoatOwnProfile" => return match backend::stoat::own::get(&handle).await {
                    Ok(profile) => (Some(profile), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                "setStoatProfile" => backend::stoat::own::set(&handle, p_str_opt(params, "displayName"), p_str_opt(params, "pronouns"), p_str_opt(params, "bio"), p_str_opt(params, "statusText")).await.map(|_| serde_json::json!({ "ok": true })),
                _ => match p_str_opt(params, "path").filter(|p| !p.is_empty()) {
                    Some(path) => backend::stoat::own::set_avatar(&handle, path).await.map(|url| serde_json::json!({ "avatarUrl": url })),
                    None => backend::stoat::own::clear_avatar(&handle).await.map(|_| serde_json::json!({ "avatarUrl": null })),
                },
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Which conversations a room has going on beside the main one.
        //
        // From the server rather than from scrollback: a thread whose root
        // has scrolled past is unreachable otherwise, which is exactly the
        // thread somebody is looking for.
        "listMatrixThreads" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listMatrixThreads requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let limit = p_i64(params, "limit", 25).clamp(1, 100) as u32;
            match backend::matrix::list_threads(state, &buffer.account_id, buffer_id, limit).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What a room has told everyone to read first.
        // What this account may do to other people here, and which roles it
        // could give them. Advisory - Discord re-checks every action - so a
        // failure to answer means no moderation entries rather than an error.
        "getDiscordPowers" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("getDiscordPowers requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let mut answer = backend::discord::guild_powers(state, &buffer.account_id, buffer_id);
            answer["roles"] = backend::discord::assignable_roles(state, &buffer.account_id, buffer_id);

            (Some(answer), None)
        }

        // Removing somebody, barring them, or putting them in timeout.
        "moderateDiscordMember" => {
            let (buffer_id, user_id, action) = match (
                p_str_opt(params, "bufferId"),
                p_str_opt(params, "userId"),
                p_str_opt(params, "action"),
            ) {
                (Some(b), Some(u), Some(a)) => (b, u, a),
                _ => return (None, Some("moderateDiscordMember requires \"bufferId\", \"userId\" and \"action\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let minutes = params.get("minutes").and_then(|v| v.as_i64());
            let reason = p_str_opt(params, "reason");
            match backend::discord::moderate_member(state, &buffer.account_id, buffer_id, user_id, action, minutes, reason).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "setDiscordMemberRole" => {
            let (buffer_id, user_id, role_id) = match (
                p_str_opt(params, "bufferId"),
                p_str_opt(params, "userId"),
                p_str_opt(params, "roleId"),
            ) {
                (Some(b), Some(u), Some(r)) => (b, u, r),
                _ => return (None, Some("setDiscordMemberRole requires \"bufferId\", \"userId\" and \"roleId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let give = params.get("give").and_then(|v| v.as_bool()).unwrap_or(true);
            match backend::discord::set_member_role(state, &buffer.account_id, buffer_id, user_id, role_id, give).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Looking after a Discord server (backend/discord/manage.rs): one call per user gesture, with the action to run.
        "discordManage" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("discordManage requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("discord:")) else {
                return (None, Some("discordManage requires a Discord \"bufferId\"".to_string()));
            };
            match backend::discord::manage::run(state, &buffer.account_id, buffer_id, p_str(params, "action", ""), params).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // One end of a Matrix call, signalled through the room.
        //
        // The media never comes near this daemon: the client has a WebRTC
        // stack and this process does not, so what crosses here is the offer,
        // the answer, the network candidates and the hangup - see
        // backend/matrix/calls.rs.
        "sendMatrixCallEvent" => {
            let (buffer_id, event_type) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "type")) {
                (Some(b), Some(t)) => (b, t),
                _ => return (None, Some("sendMatrixCallEvent requires \"bufferId\" and \"type\"".to_string())),
            };
            if !event_type.starts_with("m.call.") {
                return (None, Some("that is not a call event".to_string()));
            }
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            // Placing, taking or answering a call on an account routed through Tor would send its media around Tor.
            if matches!(event_type, "m.call.invite" | "m.call.answer" | "m.call.proceed") {
                if let Some(why) = crate::net::route::router().call_refusal(&buffer.account_id) {
                    return (None, Some(why));
                }
            }
            let Some(content) = params.get("content").filter(|c| c.is_object()).cloned() else {
                return (None, Some("sendMatrixCallEvent requires \"content\"".to_string()));
            };
            // An XMPP conversation speaks the same call vocabulary to the window and Jingle to the network.
            if buffer.account_id.starts_with("xmpp:") {
                let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
                return match backend::xmpp::calls::from_window(state, &handle, &buffer, event_type, &content).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::matrix::calls::send(state, &buffer.account_id, buffer_id, event_type, content).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Where to reach this homeserver's relay, for a call between two
        // networks that will not talk to each other directly.
        "matrixTurnServers" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("matrixTurnServers requires \"accountId\"".to_string()));
            };
            if account_id.starts_with("xmpp:") {
                let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
                return (Some(backend::xmpp::calls::turn_servers(&handle).await), None);
            }
            match backend::matrix::calls::turn_servers(state, account_id).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The threads a Discord channel or forum is holding.
        //
        // Asked for when it is opened rather than at connect: a guild can be
        // holding hundreds, and the ones this account is already in arrive
        // with the guild anyway.
        "listDiscordThreads" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listDiscordThreads requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                return match backend::fluxer::threads::list(&handle, &buffer).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            if !buffer.account_id.starts_with("discord:") {
                return (None, Some("that is not a Discord conversation".to_string()));
            }
            match backend::discord::list_threads(state, &buffer.account_id, buffer_id).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A page of a forum's posts, each with its first message.
        "listForumPosts" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listForumPosts requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let sort = p_str_opt(params, "sort").unwrap_or("active");
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                return match backend::fluxer::threads::forum_posts(&handle, &buffer, sort, offset).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            match backend::discord::list_forum_posts(state, &buffer.account_id, buffer_id, sort, offset).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Makes a post in a forum, and answers with the thread it made.
        "createForumPost" => {
            let (buffer_id, title, body) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "title"), p_str_opt(params, "body")) {
                (Some(b), Some(t), Some(m)) => (b, t, m),
                _ => return (None, Some("createForumPost requires \"bufferId\", \"title\" and \"body\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let tags: Vec<String> = params.get("tags").and_then(|v| v.as_array()).map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
            if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                return match backend::fluxer::threads::create_post(state, &handle, &buffer, title, body, &tags).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            match backend::discord::create_forum_post(state, &buffer.account_id, buffer_id, title, body, &tags).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Opens one of them as a conversation of its own.
        "openDiscordThread" => {
            let (buffer_id, thread_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "threadId")) {
                (Some(b), Some(t)) => (b, t),
                _ => return (None, Some("openDiscordThread requires \"bufferId\" and \"threadId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                return match backend::fluxer::threads::open(state, &handle, thread_id).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            match backend::discord::open_thread(state, &buffer.account_id, buffer_id, thread_id).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Every command that can be typed here, whoever implements it.
        //
        // One list rather than one per source: somebody typing a slash wants
        // to know what happens next, and whether the answer is this daemon's
        // own parser or a bot a server installed is not a distinction they
        // are asking about. The menu says which anyway, on the right, the way
        // Discord's own does.
        //
        // Built-ins are matched here rather than in the client for the reason
        // the table is here at all: the commands belong to the daemon, and a
        // second matcher in a window would be a second thing to keep in step.
        "listCommands" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listCommands requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let query = p_str(params, "query", "");
            let service = crate::model::service_of(&buffer.account_id);
            let mut out: Vec<serde_json::Value> = crate::commands::matching(service, query)
                .into_iter()
                .map(|c| {
                    serde_json::json!({
                        "name": c.name,
                        "usage": c.usage,
                        "description": c.description,
                        "source": "Built-in",
                        "kind": "builtin",
                    })
                })
                .collect();

            // And whatever this channel's bots offer, which only Discord has.
            // Its own search does the matching, so a query no built-in
            // answers can still be answered here.
            // And what the Mattermost team's integrations offer, from the server's own list.
            if service == "mattermost" {
                if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id) {
                    if let Ok(rows) = backend::mattermost::extra::commands(&handle, &buffer, query).await {
                        out.extend(rows);
                    }
                }
            }
            if service == "slack" {
                if let Some(handle) = state.runtime.slack_handle(&buffer.account_id) {
                    if let Ok(rows) = backend::slack::later::commands(&handle, query).await {
                        out.extend(rows);
                    }
                }
            }
            if service == "googlechat" {
                if let Some(handle) = state.runtime.googlechat_handle(&buffer.account_id) {
                    if let Ok(rows) = backend::googlechat::people::slash_commands(&handle, &buffer, query).await {
                        out.extend(rows);
                    }
                }
            }
            if service == "discord" {
                match backend::discord::list_commands(state, &buffer.account_id, buffer_id, query).await {
                    Ok(answer) => {
                        if let Some(rows) = answer["commands"].as_array() {
                            for row in rows {
                                out.push(serde_json::json!({
                                    "name": row["name"],
                                    "usage": backend::discord::command_usage(&row["command"]),
                                    "description": row["description"],
                                    "source": row["application"].as_str().unwrap_or("Application"),
                                    "kind": "application",
                                    "command": row["command"],
                                }));
                            }
                        }
                    }
                    // Not an error: a channel whose bots cannot be asked
                    // about still has the built-ins, and a menu that refused
                    // to open because one half of it failed would be worse
                    // than a menu missing that half.
                    Err(e) => tracing::debug!("discord: listing commands: {e:#}"),
                }
            }
            // A Telegram bot's own menu, in a conversation with that bot: what its profile lists, as Telegram's apps
            // offer it beside the message box and while a slash is typed.
            if service == "telegram" {
                // In a conversation with a bot only the bot's own commands are offered: this client's built-ins are
                // things said to a chat, and a bot is not asked to /shrug.
                if buffer.name_icon.as_deref() == Some("smart_toy") {
                    out.clear();
                }
                match backend::telegram::bots::commands(state, &buffer).await {
                    Ok(list) => {
                        for c in list.into_iter().filter(|c| query.is_empty() || crate::commands::score(query, &c.name).is_some()) {
                            out.push(serde_json::json!({
                                "name": c.name,
                                "usage": "",
                                "description": c.description,
                                "source": c.source.clone().unwrap_or_else(|| buffer.name.clone()),
                                "kind": "bot",
                            }));
                        }
                    }
                    Err(e) => tracing::debug!("telegram: listing a bot's commands: {e}"),
                }
            }
            (Some(serde_json::json!({ "commands": out })), None)
        }

        "runDiscordCommand" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("runDiscordCommand requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            // The command as Discord described it, handed straight back:
            // Discord checks it against its own copy and refuses one that has
            // been rebuilt from the parts a client happened to show.
            let Some(command) = params.get("command").filter(|c| c.is_object()) else {
                return (None, Some("runDiscordCommand requires the command it was given".to_string()));
            };
            let options = params.get("options").cloned().unwrap_or_else(|| serde_json::json!([]));
            match backend::discord::run_command(state, &buffer.account_id, buffer_id, command, options).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Pressing a button on a message, or answering one of its menus.
        "useDiscordComponent" => {
            let (buffer_id, message_id, custom_id) = match (
                p_str_opt(params, "bufferId"),
                p_str_opt(params, "messageId"),
                p_str_opt(params, "customId"),
            ) {
                (Some(b), Some(m), Some(c)) => (b, m, c),
                _ => return (None, Some("useDiscordComponent requires \"bufferId\", \"messageId\" and \"customId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let is_select = params.get("select").and_then(|v| v.as_bool()).unwrap_or(false);
            let values: Vec<String> = params
                .get("values")
                .and_then(|v| v.as_array())
                .map(|vs| vs.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            match backend::discord::use_component(state, &buffer.account_id, buffer_id, message_id, custom_id, is_select, values).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Discord's own search, over a whole server rather than this window's
        // copy of one channel.
        //
        // The filters are the ones Discord's own box takes, and they are sent
        // as names because that is what somebody types - resolving them to ids
        // happens in the backend, where the conversations are.
        "searchDiscordMessages" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("searchDiscordMessages requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if !buffer.account_id.starts_with("discord:") {
                return (None, Some("that is not a Discord conversation".to_string()));
            }
            let text = |key: &str| p_str_opt(params, key).map(str::trim).filter(|v| !v.is_empty()).map(String::from);
            let filters = backend::discord::SearchFilters {
                content: text("query"),
                from: text("from"),
                mentions: text("mentions"),
                in_channel: text("in"),
                has: text("has"),
                before: params.get("before").and_then(|v| v.as_i64()),
                after: params.get("after").and_then(|v| v.as_i64()),
                offset: params.get("offset").and_then(|v| v.as_i64()).unwrap_or(0).clamp(0, 5000),
            };
            match backend::discord::search_messages(state, &buffer.account_id, buffer_id, &filters).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Goes and gets the part of the conversation one message is in.
        //
        // What makes a pinned message or a search result reachable rather than
        // merely listed: both name a message that may be older than anything
        // stored here, and a client that could only page backwards would have
        // to read the whole conversation in between to reach it - which for a
        // pin from two years ago is not a wait, it is a refusal.
        //
        // Answers with when the message was sent, which is what a client needs
        // to read it back out of the store.
        "loadMessageContext" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("loadMessageContext requires \"bufferId\" and \"messageId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let found = if buffer.account_id.starts_with("discord:") {
                backend::discord::load_context(state, &buffer.account_id, buffer_id, message_id).await
            } else if buffer.account_id.starts_with("matrix:") {
                backend::matrix::load_context(state, &buffer.account_id, buffer_id, message_id).await
            } else if buffer.account_id.starts_with("telegram:") {
                backend::telegram::history::context(state, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.stoat_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("stoat:")) {
                backend::stoat::search::context(state, &handle, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                backend::fluxer::search::context(state, &handle, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.slack_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("slack:")) {
                backend::slack::extra::context(state, &handle, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("mattermost:")) {
                backend::mattermost::extra::context(state, &handle, &buffer, message_id).await
            } else {
                Err(anyhow::anyhow!("this service cannot be asked for one message"))
            };
            match found {
                // The window itself, not just where to find it: the client
                // would otherwise have to page backwards from what it has to
                // reach these rows, which is the walk through everything in
                // between that this call exists to avoid.
                Ok(ts) => {
                    let around = state.store.messages_around(buffer_id, ts, 50).unwrap_or_default();
                    (
                        Some(serde_json::json!({
                            "ts": ts,
                            "messages": serde_json::to_value(around).unwrap_or_default(),
                        })),
                        None,
                    )
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Reads forward from a message, towards the present.
        //
        // The other half of arriving in the middle of a conversation: what was
        // fetched around a pinned message ends somewhere, and the reader who
        // carries on downwards past it should be given the rest rather than
        // silently stepping over a hole into last week.
        "loadNewerMessages" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("loadNewerMessages requires \"bufferId\" and \"messageId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let added = if buffer.account_id.starts_with("discord:") {
                backend::discord::load_newer(state, &buffer.account_id, buffer_id, message_id).await
            } else if buffer.account_id.starts_with("matrix:") {
                backend::matrix::load_newer(state, &buffer.account_id, buffer_id, message_id).await
            } else if buffer.account_id.starts_with("telegram:") {
                backend::telegram::history::newer(state, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.stoat_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("stoat:")) {
                backend::stoat::search::newer(state, &handle, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                backend::fluxer::search::newer(state, &handle, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.slack_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("slack:")) {
                backend::slack::extra::newer(state, &handle, &buffer, message_id).await
            } else if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("mattermost:")) {
                backend::mattermost::extra::newer(state, &handle, &buffer, message_id).await
            } else {
                Err(anyhow::anyhow!("this service cannot be read forward"))
            };
            match added {
                Ok(added) => (Some(serde_json::json!({ "added": added })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What a conversation has told everyone to read first.
        //
        // One method for every service that has pins rather than one each:
        // the panel that shows them is the same panel, and the difference
        // between a Matrix pin and a Discord one is entirely on this side.
        "listPinned" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listPinned requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let answer = if buffer.account_id.starts_with("discord:") {
                backend::discord::list_pinned(state, &buffer.account_id, buffer_id).await
            } else if buffer.account_id.starts_with("matrix:") {
                backend::matrix::list_pinned(state, &buffer.account_id, buffer_id).await
            } else if buffer.account_id.starts_with("telegram:") {
                backend::telegram::pins::list(state, &buffer).await.map_err(|e| anyhow::anyhow!(e))
            } else if let Some(handle) = state.runtime.stoat_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("stoat:")) {
                backend::stoat::search::pins(&handle, &buffer).await
            } else if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                backend::fluxer::search::pins(&handle, &buffer).await
            } else if let Some(handle) = state.runtime.slack_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("slack:")) {
                backend::slack::extra::pins(&handle, &buffer).await
            } else if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("mattermost:")) {
                backend::mattermost::extra::pins(&handle, &buffer).await
            } else {
                Err(anyhow::anyhow!("this service has no pinned messages"))
            };
            match answer {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Who has reacted with one emoji, for the tooltip over a reaction.
        // Asked on hover and not carried on every message, since the services
        // that can say do so only on request.
        "listReactors" => {
            let (buffer_id, message_id, emoji) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId"), p_str_opt(params, "emoji")) {
                (Some(b), Some(m), Some(e)) => (b, m, e),
                _ => return (None, Some("listReactors requires \"bufferId\", \"messageId\" and \"emoji\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let answer = if buffer.account_id.starts_with("discord:") {
                backend::discord::list_reactors(state, &buffer.account_id, buffer_id, message_id, emoji, 10).await
            } else if buffer.account_id.starts_with("matrix:") {
                backend::matrix::list_reactors(state, &buffer.account_id, buffer_id, message_id, emoji)
            } else if buffer.account_id.starts_with("telegram:") {
                backend::telegram::people::reactors(state, &buffer, message_id, emoji).await.map_err(|e| anyhow::anyhow!(e))
            } else if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                backend::fluxer::send::reactors(&handle, &buffer, message_id, emoji).await.map_err(|e| anyhow::anyhow!(e))
            } else if let Some(handle) = state.runtime.slack_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("slack:")) {
                backend::slack::extra::reactors(&handle, &buffer, message_id, emoji).await
            } else if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("mattermost:")) {
                backend::mattermost::extra::reactors(&handle, message_id, emoji).await
            } else if let Some(handle) = state.runtime.googlechat_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("googlechat:")) {
                Ok(backend::googlechat::people::reactors(&handle, message_id, emoji))
            } else if buffer.account_id.starts_with("sneedchat:") {
                backend::sneedchat::reactors(&buffer.account_id, &buffer.name, message_id, emoji)
                    .await
                    .map(|names| serde_json::json!({ "users": names.into_iter().map(|n| serde_json::json!({ "name": n })).collect::<Vec<_>>() }))
            } else if state.accounts.get_irc(&buffer.account_id).is_some() {
                // Only those seen this run: IRC replays no reactions.
                Ok(backend::irc::reactions::list_reactors(buffer_id, message_id, emoji))
            } else {
                // Nothing else says who: the count is all there is.
                Ok(serde_json::json!({ "users": [] }))
            };
            match answer {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Pinning one, or taking the pin off. Whether this account may is the
        // server's decision, and its refusal is passed through in its words.
        "setPinned" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId").or_else(|| p_str_opt(params, "eventId"))) {
                (Some(b), Some(e)) => (b, e),
                _ => return (None, Some("setPinned requires \"bufferId\" and \"messageId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let pinned = params.get("pinned").and_then(|v| v.as_bool()).unwrap_or(true);
            let done = if buffer.account_id.starts_with("discord:") {
                backend::discord::set_pinned(state, &buffer.account_id, buffer_id, message_id, pinned).await
            } else if buffer.account_id.starts_with("matrix:") {
                backend::matrix::set_pinned(state, &buffer.account_id, buffer_id, message_id, pinned).await
            } else if buffer.account_id.starts_with("telegram:") {
                backend::telegram::pins::set(state, &buffer, message_id, pinned).await.map_err(|e| anyhow::anyhow!(e))
            } else if let Some(handle) = state.runtime.stoat_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("stoat:")) {
                backend::stoat::search::set_pinned(&handle, &buffer, message_id, pinned).await
            } else if let Some(handle) = state.runtime.slack_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("slack:")) {
                backend::slack::extra::set_pinned(state, &handle, &buffer, message_id, pinned).await
            } else if let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("mattermost:")) {
                backend::mattermost::extra::set_pinned(state, &handle, &buffer, message_id, pinned).await
            } else if let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id).filter(|_| buffer.account_id.starts_with("fluxer:")) {
                backend::fluxer::search::set_pinned(&handle, &buffer, message_id, pinned).await
            } else {
                Err(anyhow::anyhow!("this service has no pinned messages"))
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The same question asked of Stoat's own index, for what this client never read: one channel at a time.
        "searchStoatMessages" => {
            let (buffer_id, query) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "query")) {
                (Some(b), Some(q)) => (b, q),
                _ => return (None, Some("searchStoatMessages requires \"bufferId\" and \"query\"".to_string())),
            };
            if query.trim().is_empty() {
                return (Some(serde_json::json!({ "results": [], "roomNames": {}, "count": 0 })), None);
            }
            // Fluxer's search answers to the same name: one channel at a time, the same rows.
            if let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("fluxer:")) {
                let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id) else {
                    return (None, Some("that Fluxer account is not connected".to_string()));
                };
                return match backend::fluxer::search::run(&handle, &buffer, query.trim(), p_i64(params, "limit", 25) as usize).await {
                    Ok(answer) => (Some(answer), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("stoat:")) else {
                return (None, Some("that conversation is not on Stoat".to_string()));
            };
            let Some(handle) = state.runtime.stoat_handle(&buffer.account_id) else {
                return (None, Some("that Stoat account is not connected".to_string()));
            };
            match backend::stoat::search::run(&handle, &buffer, query.trim(), p_i64(params, "limit", 25) as usize).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The same question asked of Telegram's own index, for what this client never read.
        "searchTelegramMessages" => {
            let (buffer_id, query) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "query")) {
                (Some(b), Some(q)) => (b, q),
                _ => return (None, Some("searchTelegramMessages requires \"bufferId\" and \"query\"".to_string())),
            };
            if query.trim().is_empty() {
                return (Some(serde_json::json!({ "results": [], "roomNames": {}, "count": 0 })), None);
            }
            let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some("that conversation is not on Telegram".to_string()));
            };
            let account_wide = p_str_opt(params, "scope") == Some("account");
            match backend::telegram::search::run(state, &buffer, query, account_wide, p_i64(params, "limit", 25) as usize).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The same question asked of the homeserver rather than of this
        // window's own copy.
        //
        // Separate from `searchMessages` rather than folded into it: local
        // search is instant and offline, server search is a round trip that
        // can fail, and a client should be able to show the first while it
        // waits for the second. Every other protocol keeps the old method
        // untouched.
        "searchMatrixMessages" => {
            let (buffer_id, query) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "query")) {
                (Some(b), Some(q)) => (b, q),
                _ => return (None, Some("searchMatrixMessages requires \"bufferId\" and \"query\"".to_string())),
            };
            if query.trim().is_empty() {
                return (Some(serde_json::json!({ "results": [], "roomNames": {}, "count": 0 })), None);
            }
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            if !buffer.account_id.starts_with("matrix:") {
                return (None, Some("that conversation is not on Matrix".to_string()));
            }
            // "This room" or "everywhere" - the room is often exactly what
            // the person searching has forgotten.
            let room = match p_str(params, "scope", "room") {
                "account" => None,
                _ => state.runtime.get_matrix_room(buffer_id),
            };
            let limit = p_i64(params, "limit", 25).clamp(1, 100) as u32;
            match backend::matrix::search_messages(state, &buffer.account_id, room.as_deref(), query.trim(), limit).await {
                Ok(mut answer) => {
                    // Why an encrypted room comes back empty, said once here
                    // rather than guessed at by every frontend: the server
                    // holds ciphertext and cannot read it.
                    answer["encrypted"] = serde_json::json!(state.runtime.is_matrix_room_encrypted(buffer_id));
                    (Some(answer), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Calling someone directly. Opens the conversation if there is not
        // one yet, so calling from a member list works for somebody you have
        // never messaged.
        "callDiscordUser" => {
            let (account_id, user_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) {
                (Some(a), Some(u)) => (a, u),
                _ => return (None, Some("callDiscordUser requires \"accountId\" and \"userId\"".to_string())),
            };
            if let Some(why) = crate::net::route::router().call_refusal(account_id) {
                return (None, Some(why));
            }
            match backend::discord::call_user(state, account_id, user_id).await {
                Ok(buffer_id) => (Some(serde_json::json!({ "bufferId": buffer_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Starting a call in a conversation that already exists - the button
        // at the head of a DM.
        "startDiscordCall" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("startDiscordCall requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if let Some(why) = crate::net::route::router().call_refusal(&buffer.account_id) {
                return (None, Some(why));
            }
            let Some(channel_id) = state.runtime.get_discord_channel(buffer_id) else {
                return (None, Some("that conversation has no Discord channel".to_string()));
            };
            match backend::discord::start_call(state, &buffer.account_id, &channel_id).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Answering a call that is ringing, and turning one down. Both take
        // the conversation rather than the channel, because that is what a
        // frontend has in its hand when somebody presses the button.
        "acceptCall" | "declineCall" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some(format!("{method} requires \"bufferId\"")));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if method == "acceptCall" {
                if let Some(why) = crate::net::route::router().call_refusal(&buffer.account_id) {
                    return (None, Some(why));
                }
            }
            let Some(channel_id) = state.runtime.get_discord_channel(buffer_id) else {
                return (None, Some("that conversation has no Discord channel".to_string()));
            };
            let result = if method == "acceptCall" {
                backend::discord::accept_call(state, &buffer.account_id, &channel_id)
            } else {
                backend::discord::decline_call(state, &buffer.account_id, &channel_id).await
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Whether a call may be made for an account, and why not: its media would go around Tor or a proxy. Without an
        // account the question is whether everything is routed. For a call the daemon has no part in (a Google Meet
        // link, which main holds in a hidden page), so that it is refused here as every other is.
        "callsAllowed" => {
            let why = crate::net::route::router().call_refusal(p_str_opt(params, "accountId").unwrap_or(""));
            (Some(serde_json::json!({ "allowed": why.is_none(), "reason": why })), None)
        }

        // What is ringing right now. The daemon outlives any one window, so a
        // client that opens mid-call has missed the event that announced it
        // and would otherwise show nothing while the phone is still going.
        "getIncomingCalls" => {
            let calls: Vec<Value> = state
                .runtime
                .ringing_calls()
                .into_iter()
                .map(|(buffer_id, account_id, channel_id)| {
                    serde_json::json!({
                        "accountId": account_id,
                        "bufferId": buffer_id,
                        "channelId": channel_id,
                        "ringing": true
                    })
                })
                .chain(state.runtime.all_stoat_handles().into_iter().flat_map(|h| backend::stoat::events::ringing(state, &h)))
                .chain(state.runtime.all_mattermost_handles().into_iter().flat_map(|h| backend::mattermost::calls::ringing(state, &h)))
                .chain(state.runtime.all_fluxer_handles().into_iter().flat_map(|h| backend::fluxer::voice::ringing(state, &h)))
                .chain(state.runtime.all_slack_handles().into_iter().flat_map(|h| backend::slack::huddles::ringing(state, &h)))
                .chain(state.runtime.all_rocketchat_handles().into_iter().flat_map(|h| backend::rocketchat::calls::ringing(state, &h)))
                .chain(state.runtime.all_googlechat_handles().into_iter().flat_map(|h| backend::googlechat::calls::ringing(state, &h)))
                .collect();
            (Some(Value::Array(calls)), None)
        }

        // Where we are in voice, if anywhere. Reported per account because a
        // client showing a "connected" bar has to name the channel, and the
        // gateway is the only thing that knows.
        "getVoiceSession" => {
            let sessions: Vec<Value> = state
                .voice
                .connected_accounts()
                .iter()
                .filter_map(|id| {
                    let (guild_id, channel_id) = state.voice.current_channel(id)?;
                    // A DM call has no guild and so no voice channel list to
                    // look a name up in; the conversation's own buffer is what
                    // names it, which is also what a person would call it.
                    let name = guild_id
                        .as_deref()
                        .and_then(|g| {
                            state
                                .runtime
                                .discord_voice_channels(id, g)
                                .into_iter()
                                .find(|c| c.id == channel_id)
                                .map(|c| c.name)
                        })
                        .or_else(|| {
                            state
                                .runtime
                                .discord_buffer_for_channel(id, &channel_id)
                                .and_then(|b| state.runtime.get_buffer(&b))
                                .map(|b| b.name)
                        })
                        .unwrap_or_else(|| channel_id.clone());
                    Some(serde_json::json!({
                        "accountId": id,
                        "guildId": guild_id,
                        "channelId": channel_id,
                        "channelName": name,
                        // Which conversation this call is in, so a client can
                        // mark the right row rather than guessing from the
                        // account - which cannot tell one DM from another.
                        "bufferId": state.runtime.discord_buffer_for_channel(id, &channel_id),
                        // A call with no guild is a one-to-one call, which a
                        // client shows differently.
                        "isDirect": guild_id.is_none(),
                        // And a stage is listened to, which a client shows
                        // differently again.
                        "stage": guild_id.as_deref().is_some_and(|g| {
                            state.runtime.discord_voice_channels(id, g).iter().any(|c| c.id == channel_id && c.stage)
                        }),
                    }))
                })
                .collect();
            (Some(serde_json::json!(sessions)), None)
        }

        // What is actually going in and out, for a level meter - and for
        // telling "nobody is talking" apart from "their audio never arrives",
        // which are otherwise the same silence.
        "getVoiceLevels" => {
            let accounts = state.voice.connected_accounts();
            let levels: Vec<Value> = accounts
                .iter()
                .map(|id| {
                    let (heard, received) = state.voice.output_level(id).unwrap_or((0.0, 0));
                    // Everyone else in the call. Discord names a stream only
                    // when its owner starts speaking, so where that has not
                    // arrived the roster is what says who the audio can
                    // possibly be from.
                    let own = state.accounts.get_discord(id).map(|c| c.user_id).unwrap_or_default();
                    let others: Vec<String> = state
                        .runtime
                        .discord_voice_self(id)
                        .map(|channel| {
                            state
                                .runtime
                                .discord_voice_roster(id, &channel)
                                .into_iter()
                                .map(|m| m.user_id)
                                .filter(|u| *u != own)
                                .collect()
                        })
                        .unwrap_or_default();
                    serde_json::json!({
                        "accountId": id,
                        "micPeak": state.voice.input_level(id).unwrap_or(0.0),
                        // How long the voice server takes to answer, from the
                        // connection's own heartbeat; absent until the first
                        // one has come back.
                        "rttMs": backend::discord::voiceconn::round_trip_ms(id),
                        // After echo cancellation and noise suppression: what
                        // actually goes out, which the raw level above is not.
                        "sentPeak": state.voice.take_sent_peak(id),
                        "heardPeak": heard,
                        "receivedSamples": received,
                        // Who is audible right now, so a call view can ring
                        // the person talking rather than only showing that
                        // somebody is. Loudest first.
                        "speakers": state
                            .voice
                            .speakers(id, &others)
                            .into_iter()
                            .map(|(user_id, peak)| serde_json::json!({ "userId": user_id, "peak": peak }))
                            .collect::<Vec<_>>(),
                    })
                })
                .collect();
            (Some(serde_json::json!(levels)), None)
        }

        // What voice is set to use, and whether it is silenced. Read back
        // rather than assumed by a client, since a mute survives a restart and
        // a second window has to agree with the first.
        "getVoicePrefs" => (Some(serde_json::to_value(state.voice_prefs.get()).unwrap()), None),

        // Files offered over IRC. Offers and transfers are one list: what a
        // person is watching is a file arriving, and being offered is its
        // first state rather than a different kind of thing.
        "listTransfers" => {
            let rows: Vec<Value> =
                state.runtime.dcc_transfers().iter().map(backend::irc::dcc::transfer_json).collect();
            (Some(serde_json::json!(rows)), None)
        }

        // Offering somebody a file. The listening half of DCC, so it is also
        // the half with conditions on it - see offer_file.
        "sendFile" => {
            let (account_id, nick, path) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "nick"), p_str_opt(params, "path")) {
                    (Some(a), Some(n), Some(p)) => (a, n, p),
                    _ => return (None, Some("sendFile requires \"accountId\", \"nick\" and \"path\"".to_string())),
                };
            match backend::irc::dcc::offer_file(state, account_id, nick, path).await {
                Ok(id) => (Some(serde_json::json!({ "id": id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A window of a conversation between two moments, oldest first.
        //
        // Paged by time rather than by offset, because an export reads a range
        // that the paging beside it is still reaching back into - an OFFSET
        // into a table growing underneath the reader skips rows, and "after
        // the last one I saw" cannot. Pass the previous page's last timestamp
        // back as `after`.
        "getMessageRange" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("getMessageRange requires \"bufferId\"".to_string()));
            };
            let after = p_i64(params, "after", 0);
            let until = p_i64(params, "until", i64::MAX);
            let limit = p_i64(params, "limit", 500);
            match state.store.messages_between(buffer_id, after, until, limit) {
                Ok(rows) => (Some(serde_json::to_value(rows).unwrap_or_default()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // How much is held for a range, so an export can show a proportion
        // rather than a count climbing towards nothing.
        "countMessageRange" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("countMessageRange requires \"bufferId\"".to_string()));
            };
            let after = p_i64(params, "after", 0);
            let until = p_i64(params, "until", i64::MAX);
            match state.store.count_between(buffer_id, after, until) {
                Ok(n) => (Some(serde_json::json!({ "count": n, "oldestHeld": state.store.oldest_message_ts(buffer_id).ok().flatten() })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Writing a conversation to disk.
        //
        // Six calls rather than one, because the window drives the loop: the
        // HTML a message becomes is made by the renderer's own formatter, and
        // an export is meant to be what was on screen rather than a second
        // opinion about it (see export.rs). So the window walks the range and
        // renders, and everything that is not formatting is here.
        "beginExport" => {
            let (Some(account_id), Some(buffer_id), Some(title), Some(into)) = (
                p_str_opt(params, "accountId"),
                p_str_opt(params, "bufferId"),
                p_str_opt(params, "title"),
                p_str_opt(params, "into"),
            ) else {
                return (None, Some("beginExport requires \"accountId\", \"bufferId\", \"title\" and \"into\"".to_string()));
            };
            match crate::export::begin(state, account_id, buffer_id, title, into) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Whether to keep going. The loop is in the window, so this is how
        // cancel and pause reach it.
        "exportStatus" => match p_str_opt(params, "id") {
            Some(id) => match crate::export::status(state, id) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            None => (None, Some("exportStatus requires \"id\"".to_string())),
        },

        "appendExport" => {
            let (Some(id), Some(html)) = (p_str_opt(params, "id"), p_str_opt(params, "html")) else {
                return (None, Some("appendExport requires \"id\" and \"html\"".to_string()));
            };
            let done = params.get("done").and_then(Value::as_u64).unwrap_or(0);
            let total = params.get("total").and_then(Value::as_u64).unwrap_or(0);
            match crate::export::append(state, id, html, done, total) {
                Ok(()) => (Some(Value::Bool(true)), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Fetching a picture into the folder, paced so a conversation's worth
        // of them does not read as a scrape.
        "fetchExportMedia" => {
            let (Some(id), Some(url)) = (p_str_opt(params, "id"), p_str_opt(params, "url")) else {
                return (None, Some("fetchExportMedia requires \"id\" and \"url\"".to_string()));
            };
            match crate::export::fetch_media(state, id, url, p_str_opt(params, "messageId")).await {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "finishExport" => {
            let (Some(id), Some(title)) = (p_str_opt(params, "id"), p_str_opt(params, "title")) else {
                return (None, Some("finishExport requires \"id\" and \"title\"".to_string()));
            };
            match crate::export::finish(state, id, title, p_str(params, "subtitle", "")) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Said by the window when its own half failed, so the row says why
        // rather than sitting at whatever it had reached.
        "failExport" => {
            let Some(id) = p_str_opt(params, "id") else {
                return (None, Some("failExport requires \"id\"".to_string()));
            };
            crate::export::fail(state, id, p_str(params, "reason", "the export could not be finished"));
            (Some(Value::Bool(true)), None)
        }

        // Only an export can be put down and picked back up - a DCC socket
        // cannot be, which is why this is not on cancelTransfer's path.
        "pauseTransfer" => {
            let Some(id) = p_str_opt(params, "id") else {
                return (None, Some("pauseTransfer requires \"id\"".to_string()));
            };
            let paused = params.get("paused").and_then(Value::as_bool).unwrap_or(true);
            match crate::export::set_paused(state, id, paused) {
                Ok(()) => (Some(Value::Bool(true)), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "acceptTransfer" => {
            let Some(id) = p_str_opt(params, "id") else {
                return (None, Some("acceptTransfer requires \"id\"".to_string()));
            };
            backend::irc::dcc::accept(state, id);
            (Some(Value::Bool(true)), None)
        }

        // Turning down an offer and stopping one already running are the same
        // request from where the person is sitting - they want it to stop.
        "cancelTransfer" => {
            let Some(id) = p_str_opt(params, "id") else {
                return (None, Some("cancelTransfer requires \"id\"".to_string()));
            };
            backend::irc::dcc::cancel(state, id, "declined");
            (Some(Value::Bool(true)), None)
        }

        // Clearing the history of what came and went: the ones named, or a kind
        // of them (failed, finished, missing, all), optionally only those older
        // than so many days. Never the files, and never one still moving.
        "forgetTransfers" => {
            let ids: Vec<String> = params
                .get("ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let which = match p_str_opt(params, "which") {
                Some(w) => match backend::irc::dcc::Forget::parse(w) {
                    Some(which) => which,
                    None => return (None, Some(format!("forgetTransfers does not know \"{w}\": failed, finished, missing or all"))),
                },
                None if !ids.is_empty() => backend::irc::dcc::Forget::Named,
                None => return (None, Some("forgetTransfers requires \"ids\" or \"which\"".to_string())),
            };
            let older_than = params
                .get("olderThanDays")
                .and_then(Value::as_i64)
                .filter(|days| *days > 0)
                .map(|days| backend::irc::dcc::now_seconds() - days * 86_400);
            let gone = backend::irc::dcc::forget(state, which, &ids, older_than);
            (Some(serde_json::json!({ "removed": gone.len(), "ids": gone })), None)
        }

        // The resolved directory goes out alongside the setting, so a window
        // can show where files will actually land rather than an empty box
        // that means "wherever the platform puts them".
        "getDccPrefs" => {
            let prefs = state.dcc_prefs.get();
            let mut out = serde_json::to_value(&prefs).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(obj) = out.as_object_mut() {
                obj.insert("resolvedDirectory".into(), Value::String(prefs.download_dir().display().to_string()));
            }
            (Some(out), None)
        }

        "setDccPrefs" => {
            let prefs = state.dcc_prefs.update(|p| {
                if let Some(dir) = p_str_opt(params, "directory") {
                    p.directory = (!dir.is_empty()).then(|| dir.to_string());
                }
                if let Some(n) = params.get("maxBytes").and_then(|v| v.as_u64()) {
                    p.max_bytes = n;
                }
                if let Some(n) = params.get("maxTransfers").and_then(|v| v.as_u64()) {
                    // One is the smallest useful answer; zero would mean
                    // nothing could ever be accepted, which the auto-accept
                    // toggle already expresses better.
                    p.max_transfers = (n as usize).max(1);
                }
                if let Some(n) = params.get("maxRate").and_then(|v| v.as_u64()) {
                    p.max_rate = n;
                }
                if let Some(b) = params.get("autoAccept").and_then(|v| v.as_bool()) {
                    p.auto_accept = b;
                }
                if let Some(b) = params.get("autoResume").and_then(|v| v.as_bool()) {
                    p.auto_resume = b;
                }
                if let Some(ip) = p_str_opt(params, "advertisedIp") {
                    p.advertised_ip = (!ip.is_empty()).then(|| ip.to_string());
                }
            });
            state.events.emit("dccPrefsChanged", serde_json::to_value(&prefs).unwrap_or_default());
            (Some(serde_json::to_value(&prefs).unwrap_or_default()), None)
        }

        // Choosing a device. An input choice takes effect on a call already in
        // progress: the stream is moved rather than reopened, which is what
        // the desktop's own mixer does.
        "setVoiceDevice" => {
            let Some(kind) = p_str_opt(params, "kind") else {
                return (None, Some("setVoiceDevice requires \"kind\"".to_string()));
            };
            let device_id = p_str_opt(params, "deviceId").unwrap_or(crate::audio::DEFAULT_ID).to_string();
            if kind != "input" && kind != "output" {
                return (None, Some(format!("unknown device kind {kind:?}")));
            }
            if kind == "input" && !device_id.is_empty() {
                if let Err(e) = crate::audio::route_input(&device_id) {
                    return (None, Some(format!("{e:#}")));
                }
            }
            let prefs = state.voice_prefs.update(|p| {
                if kind == "input" {
                    p.input = Some(device_id.clone()).filter(|d| !d.is_empty());
                } else {
                    p.output = Some(device_id.clone()).filter(|d| !d.is_empty());
                }
            });
            state.events.emit("voicePrefsChanged", serde_json::to_value(&prefs).unwrap());
            (Some(serde_json::to_value(prefs).unwrap()), None)
        }

        // Muting the microphone, or the other people. Applied to every live
        // session rather than to one account: these are the machine's speakers
        // and microphone, and silencing them per-account would surprise anyone
        // in two calls at once.
        "setVoiceMuted" => {
            let mic = params.get("micMuted").and_then(|v| v.as_bool());
            let deaf = params.get("deafened").and_then(|v| v.as_bool());
            if mic.is_none() && deaf.is_none() {
                return (None, Some("setVoiceMuted requires \"micMuted\" or \"deafened\"".to_string()));
            }
            let prefs = state.voice_prefs.update(|p| {
                if let Some(m) = mic {
                    p.mic_muted = m;
                }
                if let Some(d) = deaf {
                    p.deafened = d;
                }
            });
            // Deafening implies not speaking either, which is what every other
            // client does and what people expect of the button.
            let mic_muted = prefs.mic_muted || prefs.deafened;
            for account_id in state.voice.connected_accounts() {
                state.voice.set_mic_muted(&account_id, mic_muted);
                crate::audio::set_playback_muted(prefs.deafened);
                backend::discord::announce_voice_flags(state, &account_id, mic_muted, prefs.deafened);
            }
            // Fluxer calls are joined by the window, but what the others are told about them is said from here.
            for handle in state.runtime.all_fluxer_handles() {
                backend::fluxer::voice::say_state(&handle, prefs.mic_muted, prefs.deafened);
            }
            state.events.emit("voicePrefsChanged", serde_json::to_value(&prefs).unwrap());
            (Some(serde_json::to_value(prefs).unwrap()), None)
        }

        // Everyone in one voice channel, named.
        //
        // Separate from listVoiceChannels, which answers per guild and so has
        // nothing to say about a one-to-one call: a DM call happens in a
        // channel that belongs to no guild, and it is exactly the call a
        // person is most likely to be looking at.
        "listVoiceMembers" => {
            let (account_id, channel_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "channelId")) {
                (Some(a), Some(c)) => (a, c),
                _ => return (None, Some("listVoiceMembers requires \"accountId\" and \"channelId\"".to_string())),
            };
            let own = state.accounts.get_discord(account_id).map(|c| c.user_id).unwrap_or_default();
            let members: Vec<Value> = state
                .runtime
                .discord_voice_roster(account_id, channel_id)
                .into_iter()
                .map(|m| voice_member_json(&m, &own))
                .collect();
            (Some(serde_json::json!(members)), None)
        }

        "listVoiceChannels" => {
            let (account_id, guild_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId")) {
                (Some(a), Some(g)) => (a, g),
                _ => return (None, Some("listVoiceChannels requires \"accountId\" and \"guildId\"".to_string())),
            };
            let own = state.accounts.get_discord(account_id).map(|c| c.user_id).unwrap_or_default();
            let channels: Vec<Value> = state
                .runtime
                .discord_voice_channels(account_id, guild_id)
                .into_iter()
                .map(|channel| {
                    let crate::runtime::VoiceChannelEntry { id, name, user_limit: limit, stage, category, position } = channel;
                    let others = state.runtime.discord_voice_occupants(account_id, &id, &own);
                    // Everyone including us, since a channel list has to show
                    // you your own presence; `empty` deliberately still means
                    // "nobody else", which is what the join rule tests.
                    let members: Vec<Value> = state
                        .runtime
                        .discord_voice_roster(account_id, &id)
                        .into_iter()
                        .map(|m| voice_member_json(&m, &own))
                        .collect();
                    serde_json::json!({
                        "id": id,
                        "name": name,
                        "userLimit": limit,
                        "stage": stage,
                        // Where it goes among the text channels: the heading by name, and the place in the numbers
                        // their buffers carry as `position`.
                        "category": category,
                        "position": position,
                        // Only while the stage is live.
                        "topic": if stage { state.runtime.discord_stage_topic(account_id, &id) } else { None },
                        "occupants": others.len(),
                        "empty": others.is_empty(),
                        "members": members
                    })
                })
                .collect();
            (Some(serde_json::json!(channels)), None)
        }

        "joinVoiceChannel" => {
            // The guild is optional: a one-to-one call is a voice connection
            // to a DM channel, which has none.
            let (account_id, channel_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "channelId")) {
                (Some(a), Some(c)) => (a, c),
                _ => return (None, Some("joinVoiceChannel requires \"accountId\" and \"channelId\"".to_string())),
            };
            if let Some(why) = crate::net::route::router().call_refusal(account_id) {
                return (None, Some(why));
            }
            let guild_id = p_str_opt(params, "guildId");
            // Both default to the cautious setting, so a caller that says
            // nothing gets an empty channel and a closed microphone.
            let options = backend::discord::voice::VoiceOptions {
                solo: params.get("soloOnly").and_then(|v| v.as_bool()).unwrap_or(true),
                transmit: params.get("transmit").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            match backend::discord::join_voice(state, account_id, guild_id, channel_id, options) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // How loud a call is: overall, or one person in it. Answered with
        // the preferences as they now stand, like the device choice.
        "setVoiceVolume" => {
            let volume = params.get("volume").and_then(|v| v.as_f64()).unwrap_or(1.0) as f32;
            let volume = volume.clamp(0.0, crate::audio::MAX_VOLUME);
            let user = p_str_opt(params, "userId").map(str::to_string);
            let prefs = state.voice_prefs.update(|p| match user {
                // Back at 100% is forgotten rather than stored, so the file
                // only lists the people somebody actually changed.
                Some(user) if (volume - 1.0).abs() < 0.005 => {
                    p.user_volumes.remove(&user);
                }
                Some(user) => {
                    p.user_volumes.insert(user, volume);
                }
                None => p.output_volume = volume,
            });
            (Some(serde_json::to_value(prefs).unwrap()), None)
        }

        // A guild's scheduled events. The count is cheap and answers whether
        // the channel list shows an events row at all; the list reads REST,
        // for how many are interested and whether this account is.
        "discordEventCount" => {
            let (account_id, guild_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId")) {
                (Some(a), Some(g)) => (a, g),
                _ => return (None, Some("discordEventCount requires \"accountId\" and \"guildId\"".to_string())),
            };
            (Some(backend::discord::events::summary(state, account_id, guild_id)), None)
        }

        "listDiscordEvents" => {
            let (account_id, guild_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId")) {
                (Some(a), Some(g)) => (a, g),
                _ => return (None, Some("listDiscordEvents requires \"accountId\" and \"guildId\"".to_string())),
            };
            match backend::discord::events::list(state, account_id, guild_id).await {
                Ok(list) => (Some(serde_json::json!(list)), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "createDiscordEvent" => {
            let (account_id, guild_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId")) {
                (Some(a), Some(g)) => (a, g),
                _ => return (None, Some("createDiscordEvent requires \"accountId\" and \"guildId\"".to_string())),
            };
            let new = backend::discord::events::NewEvent {
                name: p_str(params, "name", ""),
                description: p_str(params, "description", ""),
                start: p_str(params, "start", ""),
                end: p_str_opt(params, "end"),
                kind: p_str(params, "kind", "voice"),
                channel_id: p_str_opt(params, "channelId"),
                location: p_str_opt(params, "location"),
            };
            match backend::discord::events::create(state, account_id, guild_id, &new).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Start an event now, end one that is on, or cancel one to come.
        "setDiscordEventStatus" => {
            let (account_id, guild_id, event_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId"), p_str_opt(params, "eventId")) {
                    (Some(a), Some(g), Some(e)) => (a, g, e),
                    _ => return (None, Some("setDiscordEventStatus requires \"accountId\", \"guildId\" and \"eventId\"".to_string())),
                };
            let status = match p_str(params, "status", "") {
                "start" => 2,
                "end" => 3,
                "cancel" => 4,
                other => return (None, Some(format!("no such change to an event: {other:?}"))),
            };
            match backend::discord::events::set_status(state, account_id, guild_id, event_id, status).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Sharing an event: the invite link to copy, and the friends to
        // send it to.
        "discordEventInvite" => {
            let (account_id, guild_id, event_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId"), p_str_opt(params, "eventId")) {
                    (Some(a), Some(g), Some(e)) => (a, g, e),
                    _ => return (None, Some("discordEventInvite requires \"accountId\", \"guildId\" and \"eventId\"".to_string())),
                };
            match backend::discord::events::invite_link(state, account_id, guild_id, event_id).await {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "discordEventShareTargets" => {
            let (account_id, guild_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId")) {
                (Some(a), Some(g)) => (a, g),
                _ => return (None, Some("discordEventShareTargets requires \"accountId\" and \"guildId\"".to_string())),
            };
            (Some(serde_json::json!(backend::discord::events::share_targets(state, account_id, guild_id).await)), None)
        }

        "setDiscordEventInterest" => {
            let (account_id, guild_id, event_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId"), p_str_opt(params, "eventId")) {
                    (Some(a), Some(g), Some(e)) => (a, g, e),
                    _ => return (None, Some("setDiscordEventInterest requires \"accountId\", \"guildId\" and \"eventId\"".to_string())),
                };
            match backend::discord::events::set_interested(state, account_id, guild_id, event_id, p_bool(params, "on", true)).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The soundboard of the call this account is in: what can be played,
        // and playing one.
        "listSoundboard" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("listSoundboard requires \"accountId\"".to_string()));
            };
            let token = state.accounts.get_discord(account_id).map(|c| c.token).unwrap_or_default();
            let guild = state.voice.current_channel(account_id).and_then(|(g, _)| g);
            (Some(serde_json::json!(backend::discord::soundboard::list(state, account_id, guild.as_deref(), &token).await)), None)
        }

        "playSoundboard" => {
            let (account_id, sound_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "soundId")) {
                (Some(a), Some(s)) => (a, s),
                _ => return (None, Some("playSoundboard requires \"accountId\" and \"soundId\"".to_string())),
            };
            let Some((_, channel)) = state.voice.current_channel(account_id) else {
                return (None, Some("not in a call".to_string()));
            };
            match backend::discord::soundboard::play(state, account_id, &channel, sound_id, p_str_opt(params, "guildId")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Echo cancellation and noise suppression on a call's microphone.
        // Either or both; a call in progress follows within 20ms.
        "setVoiceProcessing" => {
            let echo = params.get("echoCancellation").and_then(|v| v.as_bool());
            let noise = params.get("noiseSuppression").and_then(|v| v.as_bool());
            let prefs = state.voice_prefs.update(|p| {
                if let Some(e) = echo {
                    p.echo_cancellation = e;
                }
                if let Some(n) = noise {
                    p.noise_suppression = n;
                }
            });
            (Some(serde_json::to_value(prefs).unwrap()), None)
        }

        // A stage: asking to speak, and moving between the audience and the
        // speakers. Both are this account's own voice state in that guild.
        "setStageHand" | "setStageSpeaker" => {
            let (account_id, guild_id, channel_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "guildId"), p_str_opt(params, "channelId")) {
                    (Some(a), Some(g), Some(c)) => (a, g, c),
                    _ => return (None, Some(format!("{method} requires \"accountId\", \"guildId\" and \"channelId\""))),
                };
            let on = p_bool(params, "on", false);
            let done = if method == "setStageHand" {
                backend::discord::set_stage_hand(state, account_id, guild_id, channel_id, on).await
            } else {
                backend::discord::set_stage_speaker(state, account_id, guild_id, channel_id, on).await
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "leaveVoiceChannel" => match p_str_opt(params, "accountId") {
            None => (None, Some("leaveVoiceChannel requires \"accountId\"".to_string())),
            Some(account_id) => (Some(serde_json::json!({ "left": backend::discord::leave_voice(state, account_id) })), None),
        },

        "partBuffer" => match p_str_opt(params, "bufferId") {
            None => (None, Some("no such buffer".to_string())),
            Some(buffer_id) => {
                if state.runtime.is_server_buffer(buffer_id) {
                    return (None, Some("this is the server buffer and can't be closed".to_string()));
                }
                match state.runtime.get_buffer(buffer_id) {
                    None => (None, Some("no such buffer".to_string())),
                    Some(buffer) => {
                        // Closing a conversation should leave it, not merely
                        // stop drawing it. Removing the buffer and nothing
                        // else meant the account was still in the room as far
                        // as everyone else in it was concerned, and the buffer
                        // came back on the next sync.
                        //
                        // What "leaving" means is the protocol's business.
                        // IRC parts a channel. Matrix leaves and forgets a
                        // room. A Discord direct message is closed, but one of
                        // a guild's channels cannot be left on its own - you
                        // are in it because you are in the guild - so that
                        // stays a local matter. Sneedchat stops that room's
                        // connection and deletes the room's history with it;
                        // a whisper conversation there is only drawn, and is
                        // simply removed.
                        if let Some(sender) = state.runtime.irc_sender(&buffer.account_id) {
                            let _ = sender.send_part(&buffer.name);
                        } else if buffer.account_id.starts_with("kick:") {
                            // Nothing to leave - watching a streamer is not a
                            // membership - so this unsubscribes the socket and
                            // forgets the handle, which is all "closing" can
                            // mean here.
                            if let Some(sender) = state.runtime.kick_sender(&buffer.account_id) {
                                let _ = sender.send(backend::kick::Command::Part(buffer.name.clone()));
                            }
                            if let Some(cfg) = state.accounts.get_kick(&buffer.account_id) {
                                let left: Vec<String> = cfg.channels.into_iter().filter(|c| *c != buffer.name).collect();
                                let _ = state.accounts.set_kick_channels(&buffer.account_id, left);
                            }
                            let _ = state.accounts.forget_channel_flags(&buffer.account_id, &buffer.name);
                        } else if buffer.account_id.starts_with("twitch:") {
                            // As Kick's: nothing to leave, so it parts the
                            // connection's channel and forgets the handle.
                            if let Some(sender) = state.runtime.twitch_sender(&buffer.account_id) {
                                let _ = sender.send(backend::twitch::Command::Part(buffer.name.clone()));
                            }
                            let _ = state.accounts.mutate_twitch(&buffer.account_id, |a| a.channels.retain(|c| *c != buffer.name));
                            let _ = state.accounts.forget_channel_flags(&buffer.account_id, &buffer.name);
                        } else if buffer.account_id.starts_with("mattermost:") {
                            // A channel is left at the server (a direct message closed), which takes the buffer away.
                            let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id) else {
                                return (None, Some("that Mattermost account is not connected".to_string()));
                            };
                            return match backend::mattermost::manage::leave_channel(state, &handle, &buffer).await {
                                Ok(()) => (Some(ok_node()), None),
                                Err(e) => (None, Some(format!("{e:#}"))),
                            };
                        } else if buffer.account_id.starts_with("slack:") {
                            // A channel is left at Slack (a direct message closed), which takes the buffer away.
                            let Some(handle) = state.runtime.slack_handle(&buffer.account_id) else {
                                return (None, Some("that Slack account is not connected".to_string()));
                            };
                            return match backend::slack::manage::leave(state, &handle, &buffer).await {
                                Ok(()) => (Some(ok_node()), None),
                                Err(e) => (None, Some(format!("{e:#}"))),
                            };
                        } else if buffer.account_id.starts_with("googlechat:") {
                            if let Err(e) = backend::googlechat::send::leave(state, &buffer).await {
                                return (None, Some(e));
                            }
                        } else if buffer.account_id.starts_with("telegram:") && backend::telegram::topics::topic_of_buffer(&buffer).is_some() {
                            // Closing one topic of a group only stops showing it: the group is left from its rail entry.
                        } else if buffer.account_id.starts_with("telegram:") {
                            if let Err(e) = backend::telegram::membership::leave(state, &buffer).await {
                                return (None, Some(e));
                            }
                            // A group's own entry on the rail goes with it.
                            if let Some(remote) = buffer.remote_id.as_deref().and_then(|r| r.split(':').next()) {
                                let rail = backend::telegram::peers::rail_id(&buffer.account_id, remote);
                                if buffer.group_id.as_deref() == Some(rail.as_str()) {
                                    state.runtime.remove_buffer_group(state, &rail);
                                    return (Some(ok_node()), None);
                                }
                            }
                        } else if buffer.account_id.starts_with("xmpp:") && buffer.kind == "channel" {
                            // Leaving a room leaves it for good: it is taken off the account's bookmarks, or it would be
                            // opened again at the next sign-in, here and on every other client.
                            if let (Some(handle), Some(room)) = (state.runtime.xmpp_handle(&buffer.account_id), buffer.remote_id.as_deref().and_then(|r| r.parse::<tokio_xmpp::jid::BareJid>().ok())) {
                                backend::xmpp::muc::leave(state, &handle, &room).await;
                                let _ = backend::xmpp::bookmarks::remove(&handle, room.as_str()).await;
                            }
                        } else if buffer.account_id.starts_with("matrix:") {
                            if let Some(room_id) = state.runtime.get_matrix_room(buffer_id) {
                                if let Err(e) = backend::matrix::leave_room(state, &buffer.account_id, &room_id).await {
                                    return (None, Some(format!("{e:#}")));
                                }
                            }
                        } else if buffer.account_id.starts_with("sneedchat:") {
                            match backend::sneedchat::leave_room(state, &buffer.account_id, &buffer.name) {
                                // Its buffer is already gone, with its history.
                                Ok(true) => return (Some(ok_node()), None),
                                Ok(false) => {}
                                Err(e) => return (None, Some(format!("{e:#}"))),
                            }
                        } else if buffer.account_id.starts_with("fluxer:") {
                            // A direct message is closed and a group is left, at Fluxer; a guild's channel is only
                            // stopped being shown here, since being in the guild is what puts it there.
                            if let (Some(handle), Some(channel)) = (state.runtime.fluxer_handle(&buffer.account_id), buffer.remote_id.as_deref()) {
                                let private = handle.world.lock().unwrap_or_else(|e| e.into_inner()).channels.get(channel).is_some_and(|c| matches!(c.kind, backend::fluxer::world::Kind::Direct | backend::fluxer::world::Kind::Group));
                                if private {
                                    if let Err(e) = backend::fluxer::people::close_private(&handle, channel).await {
                                        return (None, Some(format!("{e:#}")));
                                    }
                                }
                            }
                        } else if buffer.kind == "dm" && buffer.account_id.starts_with("discord:") {
                            if let Some(channel_id) = state.runtime.get_discord_channel(buffer_id) {
                                if let Err(e) = backend::discord::close_dm(state, &buffer.account_id, &channel_id).await {
                                    return (None, Some(format!("{e:#}")));
                                }
                            }
                        }
                        state.runtime.remove_buffer(state, buffer_id);
                        (Some(ok_node()), None)
                    }
                }
            }
        },

        // Everything that mentioned this account, across every conversation.
        //
        // Asked of the daemon rather than assembled by a client from what it
        // happens to have loaded: a mention worth an inbox is usually in a
        // channel nobody has opened, so the client has never seen it.
        "getMentions" => {
            // Channels only, which is the same rule Discord's own mentions
            // list follows. A direct message is addressed to you in its
            // entirety, so "mentioned" adds nothing there - and it already has
            // both its own page and its own tile in the column. Leaving them
            // in also dragged along every service robot that talks in a query:
            // on IRC, NickServ says your nickname in every line it sends, so
            // the page filled with "You are now identified for" and buried
            // the mentions it exists to collect.
            let buffers: Vec<String> = state
                .runtime
                .list_buffers()
                .into_iter()
                .filter(|b| b.kind == "channel")
                .map(|b| b.id)
                .collect();
            let limit = p_i64(params, "limit", 100);
            match state.store.mentions(&buffers, limit) {
                Ok(messages) => (Some(serde_json::to_value(messages).unwrap()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Where a file can be put so it can be linked to, and doing it.
        //
        // Listed rather than hard-coded into each client: the choice of where
        // somebody's files go is theirs, and a frontend drawing that menu
        // should not have to know the answer separately from the daemon that
        // performs it.
        "listUploadHosts" => (Some(serde_json::Value::Array(crate::upload::hosts())), None),

        // Leaving a whole guild or space, from its tile in the rail.
        //
        // The rail entry's own id carries everything needed - it is built as
        // "<accountId>|guild:<id>" or "<accountId>|space:<roomId>" - so there
        // is no separate lookup to do. An id of neither shape is an account's
        // own entry, which is not a thing that can be left.
        "leaveGroup" => {
            let Some(group_id) = p_str_opt(params, "groupId") else {
                return (None, Some("leaveGroup requires \"groupId\"".to_string()));
            };
            let Some((account_id, rest)) = group_id.split_once('|') else {
                return (None, Some("that is not something you can leave".to_string()));
            };
            let result = if let Some(group) = backend::steam::chatgroups::group_of_rail_id(group_id) {
                backend::steam::chatgroups::act(state, group.0, backend::steam::chatgroups::Action::Leave { group: group.1 }).await.map(|_| ()).map_err(anyhow::Error::msg)
            } else if let Some(team_id) = rest.strip_prefix("team:").filter(|_| account_id.starts_with("mattermost:")) {
                match state.runtime.mattermost_handle(account_id) {
                    Some(handle) => backend::mattermost::manage::leave_team(state, &handle, team_id).await,
                    None => Err(anyhow::anyhow!("that Mattermost account is not connected")),
                }
            } else if let Some(guild_id) = rest.strip_prefix("guild:").filter(|_| account_id.starts_with("fluxer:")) {
                match state.runtime.fluxer_handle(account_id) {
                    Some(handle) => backend::fluxer::people::leave_guild(state, &handle, guild_id).await,
                    None => Err(anyhow::anyhow!("that Fluxer account is not connected")),
                }
            } else if let Some(guild_id) = rest.strip_prefix("guild:") {
                backend::discord::leave_guild(state, account_id, guild_id).await
            } else if let Some(room_id) = rest.strip_prefix("space:") {
                backend::matrix::leave_room(state, account_id, room_id).await
            } else if let Some(server_id) = rest.strip_prefix("server:").filter(|_| account_id.starts_with("stoat:")) {
                match state.runtime.stoat_handle(account_id) {
                    Some(handle) => backend::stoat::people::leave_server(state, &handle, server_id).await,
                    None => Err(anyhow::anyhow!("that Stoat account is not connected")),
                }
            } else if rest.starts_with("tggroup:") {
                // A Telegram group is its rail entry and the one conversation under it: leaving is leaving that.
                let under: Vec<crate::model::Buffer> = state.runtime.list_buffers().into_iter().filter(|b| b.group_id.as_deref() == Some(group_id)).collect();
                // One leave covers the group, however many topics it has.
                match under.first() {
                    Some(buffer) => backend::telegram::membership::leave(state, buffer).await.map_err(anyhow::Error::msg),
                    None => Ok(()),
                }
            } else {
                return (None, Some("that is not something you can leave".to_string()));
            };
            match result {
                Ok(()) => {
                    state.runtime.remove_buffer_group(state, group_id);
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "sendMessage" => {
            let (buffer_id, body) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "body")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("sendMessage requires a known \"bufferId\" and \"body\"".to_string())),
            };
            // Only Discord has an attachment path or native replies today
            // (the "+" button and right-click Reply) - present but
            // ignored-vs-rejected depending on backend, same distinction
            // as everywhere else that's protocol-specific (e.g. autojoin/
            // NickServ being IRC-only fields on the account).
            let attachment_path = p_str_opt(params, "attachmentPath");
            // Named by the window so it can match the progress back to the
            // row it is drawing. Absent for a send with no file, and for any
            // caller that is not watching.
            let progress = p_str_opt(params, "uploadId")
                .map(|id| crate::upload::Progress::new(state.events.clone(), id));
            let progress = progress.as_ref();
            let reply_to_id = p_str_opt(params, "replyToId");
            // Whether answering pings the author: on, as Discord has it, unless
            // the window says it was switched off for this reply.
            let reply_ping = params.get("replyPing").and_then(|v| v.as_bool()).unwrap_or(true);
            // The commands that are only a way of writing something, applied
            // before anybody decides how to send it: they mean the same on
            // every service because they are just text, and doing it here is
            // what keeps them meaning the same.
            let rewritten = state
                .runtime
                .get_buffer(buffer_id)
                .and_then(|b| crate::commands::rewrite(crate::model::service_of(&b.account_id), body));
            let body: &str = rewritten.as_deref().unwrap_or(body);
            // Not hearing from somebody, typed rather than clicked. Handled
            // here rather than in each backend because the answer is the same
            // on all of them and only one of them - IRC - has ever had the
            // command: it is the same list the menu writes to.
            if let Some(buffer) = state.runtime.get_buffer(buffer_id) {
                if let Some(rest) = body.strip_prefix("/ignore").or_else(|| body.strip_prefix("/unignore")) {
                    let ignoring = body.starts_with("/ignore");
                    let target = rest.trim();
                    let line = if target.is_empty() {
                        // Asking rather than setting, which is what a bare
                        // /ignore means in the clients that have one.
                        let list = state.ignores.for_account(&buffer.account_id);
                        if list.is_empty() {
                            "ignoring nobody - /ignore <name> adds somebody".to_string()
                        } else {
                            format!("ignoring: {}", list.join(", "))
                        }
                    } else {
                        // The same call the menu entry makes, so a typed
                        // ignore and a clicked one cannot mean different
                        // things - including telling Matrix and Discord,
                        // which have lists of their own.
                        match apply_ignore(state, &buffer.account_id, target, ignoring).await {
                            Err(e) => return (None, Some(format!("{e:#}"))),
                            Ok("account") if ignoring => format!("ignoring {target} - on this account everywhere"),
                            Ok(_) if ignoring => format!("ignoring {target} - in moho, since this service has no list of its own"),
                            Ok(_) => format!("no longer ignoring {target}"),
                        }
                    };
                    state.runtime.record_message(
                        state, &buffer.account_id, &buffer.name, &buffer.kind, "*", &line, false, "system",
                        None, None, false, None, Vec::new(), Vec::new(), None,
                    );
                    return (Some(ok_node()), None);
                }
            }
            match state.runtime.get_buffer(buffer_id) {
                None => (None, Some("sendMessage requires a known \"bufferId\" and \"body\"".to_string())),
                Some(buffer) if buffer.account_id.starts_with("discord:") => match state.accounts.get_discord(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => {
                        // One path, or several that make one message.
                        let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                            Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                            None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                        };
                        // Which of them are to be hidden behind a spoiler.
                        let spoilers: Vec<&str> = params
                            .get("spoilerPaths")
                            .and_then(|v| v.as_array())
                            .map(|list| list.iter().filter_map(|v| v.as_str()).collect())
                            .unwrap_or_default();
                        let attachments: Vec<(String, bool)> = paths.iter().map(|p| (p.clone(), spoilers.contains(&p.as_str()))).collect();
                        let result = if paths.is_empty() {
                            backend::discord::send_message(state, buffer_id, &cfg.token, body, reply_to_id, reply_ping).await
                        } else {
                            let sent = backend::discord::send_attachments(state, buffer_id, &cfg.token, body, &attachments, (reply_to_id, reply_ping), progress).await;
                            if let Some(p) = progress {
                                p.done(sent.as_ref().err().map(|e| e.to_string()).as_deref());
                            }
                            sent
                        };
                        match result {
                            Ok(()) => (Some(ok_node()), None),
                            Err(e) => (None, Some(format!("{e:#}"))),
                        }
                    }
                },
                Some(buffer) if buffer.account_id.starts_with("xmpp:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let files: Vec<(String, bool)> = paths.into_iter().map(|p| (p, false)).collect();
                    let sent = backend::xmpp::send::send_files(state, &buffer, body, &files, reply_to_id, progress, None).await;
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("slack:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let files: Vec<(String, bool)> = paths.into_iter().map(|p| (p, false)).collect();
                    // A slash command is Slack's to run, except the few that only change what is sent (backend/slack/later.rs).
                    let mut body = body.to_string();
                    if files.is_empty() && body.starts_with('/') && !body.starts_with("//") && !body.starts_with("/me ") {
                        let Some(handle) = state.runtime.slack_handle(&buffer.account_id) else {
                            return (None, Some("that Slack account is not connected".to_string()));
                        };
                        match backend::slack::later::command(state, &handle, &buffer, &body, reply_to_id).await {
                            Ok(Some(instead)) => body = instead,
                            Ok(None) => return (Some(ok_node()), None),
                            Err(e) => return (None, Some(format!("{e:#}"))),
                        }
                    }
                    let body = body.as_str();
                    let sent = if files.is_empty() {
                        backend::slack::send::send(state, &buffer, body, reply_to_id, p_bool(params, "alsoToChannel", false)).await
                    } else {
                        backend::slack::send::send_files(state, &buffer, body, &files, reply_to_id, progress).await
                    };
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("mattermost:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let files: Vec<(String, bool)> = paths.into_iter().map(|p| (p, false)).collect();
                    // A slash command that is not moho's own is the server's: run there, as Mattermost's app runs it.
                    if files.is_empty() && body.starts_with('/') && !body.starts_with("//") {
                        let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id) else {
                            return (None, Some("that Mattermost account is not connected".to_string()));
                        };
                        return match backend::mattermost::extra::run_command(state, &handle, &buffer, body, reply_to_id).await {
                            Ok(()) => (Some(ok_node()), None),
                            Err(e) => (None, Some(format!("{e:#}"))),
                        };
                    }
                    let priority = p_str_opt(params, "priority").map(|p| (p, params.get("requestAck").and_then(|v| v.as_bool()).unwrap_or(false)));
                    let sent = if files.is_empty() {
                        backend::mattermost::send::send_with(state, &buffer, body, reply_to_id, &[], priority).await
                    } else {
                        backend::mattermost::send::send_files(state, &buffer, body, &files, reply_to_id, progress).await
                    };
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("stoat:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let spoilers: Vec<&str> = params.get("spoilerPaths").and_then(|v| v.as_array()).map(|list| list.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
                    let files: Vec<(String, bool)> = paths.iter().map(|p| (p.clone(), spoilers.contains(&p.as_str()))).collect();
                    let sent = backend::stoat::send::send_files(state, &buffer, body, &files, reply_to_id, progress).await;
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("fluxer:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let spoilers: Vec<&str> = params.get("spoilerPaths").and_then(|v| v.as_array()).map(|list| list.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
                    let files: Vec<(String, bool)> = paths.iter().map(|p| (p.clone(), spoilers.contains(&p.as_str()))).collect();
                    let silent = params.get("silent").and_then(|v| v.as_bool()).unwrap_or(false);
                    let sent = backend::fluxer::send::send_files(state, &buffer, body, &files, reply_to_id, silent, progress).await;
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("googlechat:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    // A reply in a thread names the thread's topic; otherwise reply_to_id is a quote-reply.
                    let thread = p_str_opt(params, "threadId").or(reply_to_id.filter(|_| p_bool(params, "inThread", false)));
                    let quote = if thread.is_none() { reply_to_id } else { None };
                    let sent = backend::googlechat::send::send_message(state, &buffer, body, thread, quote, &paths).await;
                    if let Some(p) = progress {
                        if !paths.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("rocketchat:") => {
                    let Some(handle) = state.runtime.rocketchat_handle(&buffer.account_id) else {
                        return (None, Some("that Rocket.Chat account is not connected".to_string()));
                    };
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let tmid = p_str_opt(params, "tmid").or(reply_to_id.filter(|_| p_bool(params, "inThread", false)));
                    let tshow = p_bool(params, "tshow", false);
                    let quote = if tmid.is_none() { reply_to_id } else { None };
                    if !paths.is_empty() {
                        let rid = buffer.remote_id.as_deref().unwrap_or("");
                        let mut last_err: Option<String> = None;
                        for (idx, p) in paths.iter().enumerate() {
                            let path = std::path::Path::new(p);
                            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
                            match tokio::fs::read(path).await {
                                Ok(bytes) => {
                                    let desc = if idx == 0 && !body.is_empty() { Some(body) } else { None };
                                    if let Err(e) = backend::rocketchat::media::upload_file(&handle, rid, fname, "application/octet-stream", bytes, desc, tmid).await {
                                        last_err = Some(format!("{e:#}"));
                                    }
                                }
                                Err(e) => last_err = Some(format!("reading attachment: {e}")),
                            }
                        }
                        if let Some(p) = progress {
                            p.done(last_err.as_deref());
                        }
                        match last_err {
                            None => (Some(ok_node()), None),
                            Some(e) => (None, Some(e)),
                        }
                    } else if let Some(rest) = body.strip_prefix('/') {
                        // Execute Rocket.Chat slash command (`/shrug`, `/topic`, `/invite`, etc.)
                        let mut parts = rest.splitn(2, char::is_whitespace);
                        let cmd = parts.next().unwrap_or("");
                        let cmd_params = parts.next().unwrap_or("").trim();
                        let rid = buffer.remote_id.as_deref().unwrap_or("");
                        match backend::rocketchat::extras::run_command(&handle, rid, cmd, cmd_params, tmid).await {
                            Ok(_) => (Some(ok_node()), None),
                            Err(_) => {
                                // Fall back to plain message if not a registered server command
                                match backend::rocketchat::send::send_message(state, &handle, &buffer, body, tmid, tshow, quote).await {
                                    Ok(_) => (Some(ok_node()), None),
                                    Err(e) => (None, Some(format!("{e:#}"))),
                                }
                            }
                        }
                    } else {
                        match backend::rocketchat::send::send_message(state, &handle, &buffer, body, tmid, tshow, quote).await {
                            Ok(_) => (Some(ok_node()), None),
                            Err(e) => (None, Some(format!("{e:#}"))),
                        }
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("signal:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    // The window's spoiler mark: Signal has no hidden files, and sends the marked one as view-once.
                    let marked: Vec<&str> = params.get("spoilerPaths").and_then(|v| v.as_array()).map(|list| list.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
                    let files: Vec<(String, bool)> = paths.iter().map(|p| (p.clone(), marked.contains(&p.as_str()))).collect();
                    let sent = backend::signal::send::files(state, &buffer, body, &files, reply_to_id, progress).await;
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("telegram:") && params.get("thread").and_then(|v| v.as_bool()).unwrap_or(false) && attachment_path.is_none() && reply_to_id.is_some() => {
                    match backend::telegram::threads::reply(state, &buffer, reply_to_id.unwrap_or_default(), body).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("telegram:") => {
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let spoilers: Vec<&str> = params.get("spoilerPaths").and_then(|v| v.as_array()).map(|list| list.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
                    let files: Vec<(String, bool)> = paths.iter().map(|p| (p.clone(), spoilers.contains(&p.as_str()))).collect();
                    let sent = backend::telegram::send::send_files(state, &buffer, body, &files, reply_to_id, progress).await;
                    if let Some(p) = progress {
                        if !files.is_empty() {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                    }
                    match sent {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("steam:") => {
                    // Steam has no replies or edits for a direct message in
                    // this client yet: what arrives that it cannot use is
                    // ignored rather than refused, as elsewhere. Files it has.
                    let paths: Vec<String> = match params.get("attachmentPaths").and_then(|v| v.as_array()) {
                        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                        None => attachment_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
                    };
                    let result = if paths.is_empty() {
                        backend::steam::send_message(state, &buffer, body).await
                    } else if backend::steam::chatgroups::is_room(&buffer) {
                        Err("Steam only takes pictures and videos in direct messages here so far".to_string())
                    } else {
                        let spoilers: Vec<&str> = params
                            .get("spoilerPaths")
                            .and_then(|v| v.as_array())
                            .map(|list| list.iter().filter_map(|v| v.as_str()).collect())
                            .unwrap_or_default();
                        let files: Vec<(String, bool)> = paths.iter().map(|p| (p.clone(), spoilers.contains(&p.as_str()))).collect();
                        let sent = backend::steam::send_files(state, &buffer, body, &files, progress).await;
                        if let Some(p) = progress {
                            p.done(sent.as_ref().err().map(String::as_str));
                        }
                        sent
                    };
                    match result {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("kick:") => {
                    let Some(cfg) = state.accounts.get_kick(&buffer.account_id) else {
                        return (None, Some("account not connected".to_string()));
                    };
                    // The one thing a signed-out Kick account cannot do. Said
                    // plainly, because "not connected" would be a lie - it is
                    // connected, and reading fine.
                    let Some(token) = cfg.token.as_deref().filter(|t| !t.is_empty()) else {
                        return (None, Some("sign in to Kick from Accounts to talk in chat".to_string()));
                    };
                    // Sending in an idle or not-yet-connected Kick channel connects
                    // it first, then sends once; an error is returned if it cannot.
                    state.runtime.demand_touch_for_send(state, buffer_id);
                    if state.runtime.channel_state_of(buffer_id) != Some(crate::model::ChannelState::Connected)
                        || state.runtime.kick_channel(buffer_id).is_none()
                    {
                        let Some(sender) = state.runtime.kick_sender(&buffer.account_id) else {
                            return (None, Some("that Kick account is not connected".to_string()));
                        };
                        let (reply, answer) = tokio::sync::oneshot::channel();
                        if sender.send(backend::kick::Command::Connect(buffer.name.clone(), Some(reply))).is_err() {
                            return (None, Some("that Kick account is not connected".to_string()));
                        }
                        match tokio::time::timeout(std::time::Duration::from_secs(30), answer).await {
                            Ok(Ok(Ok(()))) => {}
                            Ok(Ok(Err(e))) => return (None, Some(e)),
                            Ok(Err(_)) => return (None, Some("the Kick connection dropped before the channel connected".to_string())),
                            Err(_) => return (None, Some("Kick took too long to connect to that channel".to_string())),
                        }
                    }
                    let Some(channel) = state.runtime.kick_channel(buffer_id) else {
                        return (None, Some("that channel is not connected".to_string()));
                    };
                    // A reply needs the whole of what it answers, not just an
                    // id: Kick carries the original's text and author in the
                    // message so it quotes in everybody's window. All of it is
                    // in scrollback already, so this is a lookup rather than a
                    // round trip - and a reply to something that has scrolled
                    // out of the cap still sends, as an ordinary message,
                    // because losing the message would be the worse trade.
                    let reply_to = reply_to_id
                        .and_then(|id| state.store.get_message(buffer_id, id).ok().flatten())
                        .map(|m| backend::kick::api::ReplyTo {
                            message_id: m.id,
                            body: m.body,
                            sender_id: m.sender_id.as_deref().and_then(|s| s.parse().ok()),
                            sender_name: m.from,
                        });
                    // Kick chat has no attachments, so one is ignored rather
                    // than refused - the same way every other protocol-specific
                    // field is where it does not apply.
                    let http = match backend::kick::api::client() {
                        Ok(c) => c,
                        Err(e) => return (None, Some(format!("{e:#}"))),
                    };
                    match backend::kick::api::send_message(&http, token, channel.chatroom_id, body, reply_to.as_ref()).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("twitch:") => {
                    // Twitch's chat is one connection with the account's
                    // channels on it: the message goes down it, and the
                    // answer says whether Twitch can have it. No attachments:
                    // Twitch chat has none, so one is ignored as Kick's is.
                    let Some(sender) = state.runtime.twitch_sender(&buffer.account_id) else {
                        return (None, Some("that Twitch account is not connected".to_string()));
                    };
                    // A whisper is a conversation of its own and is sent by the official API.
                    if buffer.kind == "dm" {
                        // Sending in an idle or not-yet-connected Twitch channel connects
                    // it first, then sends once; an error is returned if it cannot.
                    state.runtime.demand_touch_for_send(state, buffer_id);
                    if state.runtime.channel_state_of(buffer_id) != Some(crate::model::ChannelState::Connected) {
                        let (reply, answer) = tokio::sync::oneshot::channel();
                        if sender.send(backend::twitch::Command::Connect(buffer.name.clone(), Some(reply))).is_err() {
                            return (None, Some("that Twitch account is not connected".to_string()));
                        }
                        match tokio::time::timeout(std::time::Duration::from_secs(30), answer).await {
                            Ok(Ok(Ok(()))) => {}
                            Ok(Ok(Err(e))) => return (None, Some(e)),
                            Ok(Err(_)) => return (None, Some("the Twitch connection dropped before the channel connected".to_string())),
                            Err(_) => return (None, Some("Twitch took too long to connect to that channel".to_string())),
                        }
                    }
                    let (respond, answer) = tokio::sync::oneshot::channel();
                        let command = backend::twitch::Command::Act {
                            channel: String::new(),
                            action: backend::twitch::moderation::Action::Whisper { to: buffer.name.trim_start_matches('@').to_string(), text: body.to_string() },
                            target_id: None,
                            respond,
                        };
                        if sender.send(command).is_err() {
                            return (None, Some("that Twitch account is not connected".to_string()));
                        }
                        return match tokio::time::timeout(std::time::Duration::from_secs(20), answer).await {
                            Ok(Ok(Ok(_))) => (Some(ok_node()), None),
                            Ok(Ok(Err(e))) => (None, Some(e)),
                            Ok(Err(_)) => (None, Some("the Twitch connection dropped before the whisper was sent".to_string())),
                            Err(_) => (None, Some("Twitch took too long to take that whisper".to_string())),
                        };
                    }
                    // Sending in an idle or not-yet-connected Twitch channel connects
                    // it first, then sends once; an error is returned if it cannot.
                    state.runtime.demand_touch_for_send(state, buffer_id);
                    if state.runtime.channel_state_of(buffer_id) != Some(crate::model::ChannelState::Connected) {
                        let (reply, answer) = tokio::sync::oneshot::channel();
                        if sender.send(backend::twitch::Command::Connect(buffer.name.clone(), Some(reply))).is_err() {
                            return (None, Some("that Twitch account is not connected".to_string()));
                        }
                        match tokio::time::timeout(std::time::Duration::from_secs(30), answer).await {
                            Ok(Ok(Ok(()))) => {}
                            Ok(Ok(Err(e))) => return (None, Some(e)),
                            Ok(Err(_)) => return (None, Some("the Twitch connection dropped before the channel connected".to_string())),
                            Err(_) => return (None, Some("Twitch took too long to connect to that channel".to_string())),
                        }
                    }
                    let (respond, answer) = tokio::sync::oneshot::channel();
                    let command = backend::twitch::Command::Say {
                        channel: buffer.name.clone(),
                        text: body.to_string(),
                        reply_to: reply_to_id.map(str::to_string),
                        respond,
                    };
                    if sender.send(command).is_err() {
                        return (None, Some("that Twitch account is not connected".to_string()));
                    }
                    match tokio::time::timeout(std::time::Duration::from_secs(20), answer).await {
                        Ok(Ok(Ok(()))) => (Some(ok_node()), None),
                        Ok(Ok(Err(e))) => (None, Some(e)),
                        Ok(Err(_)) => (None, Some("the Twitch connection dropped before the message was sent".to_string())),
                        Err(_) => (None, Some("Twitch took too long to take that message".to_string())),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("sneedchat:") => {
                    // Sneedchat answers somebody by name rather than by
                    // message id, so a reply needs whoever wrote the message
                    // being replied to. A reply to something no longer in
                    // scrollback still sends, just without the mention -
                    // losing the message would be the worse trade.
                    let reply_to = reply_to_id
                        .and_then(|id| state.store.get_message(buffer_id, id).ok().flatten())
                        .map(|m| backend::sneedchat::ReplyTo { from: m.from, id: m.id, body: m.body });
                    // Unlike Discord, Sneedchat's own chat protocol has no
                    // upload endpoint at all - see backend::sneedchat::
                    // send_attachment's own doc comment for how this
                    // still ends up posting a real image. The host choice
                    // reaches it the same way it reaches IRC below; without
                    // that it always went to postimg.cc, which takes images
                    // and nothing else.
                    let result = match attachment_path {
                        Some(path) => {
                            let host = p_str_opt(params, "uploadHost").and_then(crate::upload::Host::parse);
                            backend::sneedchat::send_attachment(state, &buffer.account_id, &buffer.name, body, path, host, progress)
                                .await
                        }
                        None => backend::sneedchat::send_message(state, &buffer.account_id, &buffer.name, body, reply_to).await,
                    };
                    match result {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => {
                            // Said here as well as handed back: the window shows
                            // the reason for a moment, and the log keeps it.
                            tracing::warn!("sneedchat[{}]: sending failed{}: {e:#}", buffer.account_id, if attachment_path.is_some() { " (with a file)" } else { "" });
                            (None, Some(format!("{e:#}")))
                        }
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("matrix:") => match state.accounts.get_matrix(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::matrix::send_message(state, &buffer.account_id, buffer_id, &cfg.access_token, body, reply_to_id, params.get("thread").and_then(|v| v.as_bool()).unwrap_or(false), attachment_path).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if reply_to_id.is_some() && crate::model::service_of(&buffer.account_id) != "irc" => (None, Some("replies aren't supported for this service".to_string())),
                Some(buffer) => match state.runtime.irc_sender(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(sender) => {
                        // IRC carries text and nothing else, so an attachment
                        // is uploaded and the link sent - which is what a
                        // person does by hand on IRC anyway. The caption goes
                        // with it on the same line rather than as a second
                        // message, so the two cannot arrive out of order or
                        // be split by somebody else talking.
                        let body = match attachment_path {
                            None => body.to_string(),
                            Some(path) => {
                                let host = p_str_opt(params, "uploadHost")
                                    .and_then(crate::upload::Host::parse)
                                    .unwrap_or(crate::upload::Host::Catbox);
                                match crate::upload::upload_reporting(host, path, p_str_opt(params, "uploadRetention"), progress).await {
                                    Ok(link) if body.is_empty() => link,
                                    Ok(link) => format!("{body} {link}"),
                                    Err(e) => return (None, Some(format!("{e:#}"))),
                                }
                            }
                        };
                        // IRC has no replies of its own: the author's name goes in front of the words, as people write it,
                        // and the link to what was answered is put back on the line when the network returns it.
                        let reply = reply_to_id.and_then(|id| state.store.get_message(buffer_id, id).ok().flatten()).map(|m| crate::model::ReplyPreview {
                            id: m.id,
                            from: m.from,
                            body: m.body,
                            ..Default::default()
                        });
                        let sent = match reply {
                            Some(reply) => backend::irc::send_reply(state, &buffer.account_id, &sender, &buffer.name, &body, reply),
                            None => backend::irc::send_message(state, &buffer.account_id, &sender, &buffer.name, &body),
                        };
                        match sent {
                            Ok(()) => (Some(ok_node()), None),
                            Err(e) => (None, Some(format!("{e:#}"))),
                        }
                    }
                },
            }
        }

        "editMessage" => {
            let (buffer_id, msg_id, body) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId"), p_str_opt(params, "body")) {
                (Some(b), Some(m), Some(body)) => (b, m, body),
                _ => return (None, Some("editMessage requires \"bufferId\", \"messageId\" and \"body\"".to_string())),
            };
            match state.runtime.get_buffer(buffer_id) {
                None => (None, Some("no such buffer".to_string())),
                Some(buffer) if buffer.account_id.starts_with("discord:") => match state.accounts.get_discord(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::discord::edit_message(state, buffer_id, &cfg.token, msg_id, body).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("xmpp:") => match backend::xmpp::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("slack:") => match backend::slack::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("mattermost:") => match backend::mattermost::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("googlechat:") => match backend::googlechat::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("stoat:") => match backend::stoat::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("fluxer:") => match backend::fluxer::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("rocketchat:") => match state.runtime.rocketchat_handle(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(handle) => match backend::rocketchat::send::edit_message(state, &handle, &buffer, msg_id, body).await {
                        Ok(_) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("signal:") => match backend::signal::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("telegram:") => match backend::telegram::send::edit(state, &buffer, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::edit_message(state, &buffer.account_id, &buffer.name, msg_id, body).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                Some(buffer) if buffer.account_id.starts_with("matrix:") => match state.accounts.get_matrix(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::matrix::edit_message(state, &buffer.account_id, buffer_id, &cfg.access_token, msg_id, body).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(_) => (None, Some("editing isn't supported for this service".to_string())),
            }
        }

        // Adds or removes *our own* reaction on a message - toggled from
        // the client side (its reaction pills / message hover toolbar).
        // Sneedchat has no reaction concept of its own.
        "toggleReaction" => {
            let (buffer_id, msg_id, emoji) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId"), p_str_opt(params, "emoji")) {
                (Some(b), Some(m), Some(e)) => (b, m, e),
                _ => return (None, Some("toggleReaction requires \"bufferId\", \"messageId\" and \"emoji\"".to_string())),
            };
            let add = p_bool(params, "add", true);
            match state.runtime.get_buffer(buffer_id) {
                None => (None, Some("no such buffer".to_string())),
                Some(buffer) if buffer.account_id.starts_with("discord:") => match state.accounts.get_discord(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::discord::toggle_reaction(state, buffer_id, &cfg.token, msg_id, emoji, add).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("matrix:") => match state.accounts.get_matrix(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::matrix::toggle_reaction(state, &buffer.account_id, buffer_id, &cfg.access_token, msg_id, emoji, add).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("xmpp:") => match backend::xmpp::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("slack:") => match backend::slack::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("mattermost:") => match backend::mattermost::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("googlechat:") => match backend::googlechat::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("stoat:") => match backend::stoat::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("fluxer:") => match backend::fluxer::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("rocketchat:") => match state.runtime.rocketchat_handle(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(handle) => match backend::rocketchat::send::react(&handle, msg_id, emoji, add).await {
                        Ok(_) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::react(&buffer.account_id, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                Some(buffer) if buffer.account_id.starts_with("signal:") => match backend::signal::send::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("telegram:") => match backend::telegram::reactions::toggle(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("steam:") && backend::steam::chatgroups::is_room(&buffer) => match backend::steam::chatgroups::react(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("steam:") => match backend::steam::reactions::toggle(state, &buffer, msg_id, emoji, add).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                // IRC, where the network relays `+draft/react`.
                Some(buffer) if state.accounts.get_irc(&buffer.account_id).is_some() => match backend::irc::reactions::toggle(state, &buffer, msg_id, emoji, add) {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(_) => (None, Some("reactions aren't supported for this service".to_string())),
            }
        }

        "deleteMessage" => {
            let (buffer_id, msg_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("deleteMessage requires \"bufferId\" and \"messageId\"".to_string())),
            };
            match state.runtime.get_buffer(buffer_id) {
                None => (None, Some("no such buffer".to_string())),
                Some(buffer) if buffer.account_id.starts_with("discord:") => match state.accounts.get_discord(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::discord::delete_message(state, buffer_id, &cfg.token, msg_id).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("xmpp:") => match backend::xmpp::send::delete(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("slack:") => match backend::slack::send::delete(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("mattermost:") => match backend::mattermost::send::delete(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("googlechat:") => match backend::googlechat::send::delete(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("stoat:") => match backend::stoat::send::delete(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("fluxer:") => match backend::fluxer::send::delete(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("rocketchat:") => match state.runtime.rocketchat_handle(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(handle) => match backend::rocketchat::send::delete_message(state, &handle, &buffer, msg_id).await {
                        Ok(_) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                Some(buffer) if buffer.account_id.starts_with("signal:") => {
                    // For everyone unless the window says it is only to be removed from this computer.
                    let everyone = params.get("forEveryone").and_then(|v| v.as_bool()).unwrap_or(true);
                    match backend::signal::send::delete(state, &buffer, msg_id, everyone).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("telegram:") => {
                    // For everyone unless the window says it is only to be removed from this account's view.
                    let everyone = params.get("forEveryone").and_then(|v| v.as_bool()).unwrap_or(true);
                    match backend::telegram::send::delete(state, &buffer, msg_id, everyone).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("kick:") => {
                    match (kick_credential(state, &buffer.account_id), state.runtime.kick_channel(buffer_id)) {
                        (Err(e), _) => (None, Some(e)),
                        (_, None) => (None, Some("that channel is not being watched".to_string())),
                        (Ok((http, token)), Some(channel)) => {
                            match backend::kick::api::delete_message(&http, &token, channel.chatroom_id, msg_id).await {
                                Ok(()) => (Some(ok_node()), None),
                                Err(e) => (None, Some(format!("{e:#}"))),
                            }
                        }
                    }
                }
                Some(buffer) if buffer.account_id.starts_with("steam:") && backend::steam::chatgroups::is_room(&buffer) => match backend::steam::chatgroups::delete_message(state, &buffer, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                Some(buffer) if buffer.account_id.starts_with("sneedchat:") => match backend::sneedchat::delete_message(state, &buffer.account_id, &buffer.name, msg_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                Some(buffer) if buffer.account_id.starts_with("matrix:") => match state.accounts.get_matrix(&buffer.account_id) {
                    None => (None, Some("account not connected".to_string())),
                    Some(cfg) => match backend::matrix::delete_message(state, &buffer.account_id, buffer_id, &cfg.access_token, msg_id).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    },
                },
                // IRC, where the network offers `draft/message-redaction`.
                // Every other service here has always had this; IRC is where
                // the menu entry existed and did nothing.
                Some(buffer) if state.accounts.get_irc(&buffer.account_id).is_some() => {
                    if !state.runtime.irc_has_cap(&buffer.account_id, "draft/message-redaction") {
                        return (None, Some("this network has no way to take a message back".to_string()));
                    }
                    let Some(sender) = state.runtime.irc_sender(&buffer.account_id) else {
                        return (None, Some("account not connected".to_string()));
                    };
                    match backend::irc::drafts::redact(&sender, &buffer.name, msg_id, None) {
                        // Not removed here: the server decides whether this
                        // was allowed and says so by sending REDACT back,
                        // which is what removes it. Taking it off screen now
                        // would be showing a deletion that may not happen.
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                Some(_) => (None, Some("deleting isn't supported for this service".to_string())),
            }
        }

        // QR login is inherently async/multi-step - this just kicks it off
        // and returns immediately; progress and the eventual result arrive
        // via discordLoginQr/discordLoginScanned/discordLoginResult events
        // tagged with this loginId (see backend/discord/login.rs).
        // An optional "accountId" re-authenticates that existing account
        // instead of adding a new one - the usual reason to run this again is
        // a token Discord revoked, not a second account. Logging into a
        // different account than the one named is refused rather than
        // quietly adding it alongside.
        "addDiscordAccount" => {
            let login_id = format!("discord-login-{}", crate::model::next_message_id());
            let reauth = p_str_opt(params, "accountId").map(String::from);
            let route = match capture_sign_in_route(state, "discord", params, reauth.as_deref()).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            backend::discord::start_qr_login(state.clone(), login_id.clone(), reauth, route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // A token a frontend already obtained, by signing in on Discord's own
        // login page in a real browser window.
        //
        // Synchronous where the other two are not, and that is the point of
        // it: captcha, two-factor and device verification all happened in
        // that window, on Discord's own page, so there is no challenge left
        // to relay back and forth. All that remains is to check the token
        // works and save the account.
        "addDiscordAccountToken" => {
            let Some(token) = p_str_opt(params, "token") else {
                return (None, Some("addDiscordAccountToken requires \"token\"".to_string()));
            };
            let login_id = format!("discord-login-{}", crate::model::next_message_id());
            let reauth = p_str_opt(params, "accountId").map(String::from);
            let route = match capture_sign_in_route(state, "discord", params, reauth.as_deref()).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            match backend::discord::finish_token_login(state, &login_id, token.to_string(), reauth, route).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Tor bootstrap + login (+ a possible proof-of-work solve) can take
        // anywhere from instant to over a minute - same async-kickoff shape
        // as addDiscordAccount, with progress/result arriving via
        // sneedChatLoginStatus/sneedChatLoginResult events (see backend/
        // sneedchat/connect.rs's start_login).
        "addSneedChatAccount" => {
            // The username is trimmed because the account's id is made from
            // it; the password is not, because spaces in one are its own.
            let (username, password) = match (p_str_opt(params, "username").map(str::trim), p_str_opt(params, "password")) {
                (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => (u.to_string(), p.to_string()),
                _ => return (None, Some("addSneedChatAccount requires \"username\" and \"password\"".to_string())),
            };
            let username_for_cookies = username.clone();
            let existing_id = format!("sneedchat:{username_for_cookies}");
            let existing_routed = state.accounts.is_routed(&existing_id) || p_str_opt(params, "accountId").is_some_and(|id| state.accounts.is_routed(id));
            let config = crate::accounts::SneedChatAccountConfig {
                username,
                password,
                totp_secret: p_str_opt(params, "totpSecret").map(str::trim).filter(|s| !s.is_empty()).map(String::from),
                host: p_str_opt(params, "host").map(String::from).unwrap_or_else(|| backend::sneedchat::DEFAULT_ONION.to_string()),
                tor_mode: p_str_opt(params, "torMode").map(String::from).unwrap_or_else(|| "embedded".to_string()),
                // The open internet unless asked otherwise or an existing account is already routed.
                use_tor: p_bool(params, "useTor", false) || existing_routed,
                // Never strict at sign-in; the account store keeps an existing
                // account's strict routing across a re-login.
                strict_route: false,
                proxy: p_str_opt(params, "proxy").map(String::from),
                rooms: parse_sneedchat_rooms(params).unwrap_or_default(),
                rooms_chosen: false,
                display_name: None,
                user_id: None,
                // Kept from a previous browser sign-in when this is the same
                // account being re-added with a corrected password: a live
                // session is the one thing here that still gets anybody in.
                cookies: state
                    .accounts
                    .get_sneedchat(&format!("sneedchat:{username_for_cookies}"))
                    .map(|old| old.cookies)
                    .unwrap_or_default(),
            };
            let login_id = format!("sneedchat-login-{}", crate::model::next_message_id());
            match backend::sneedchat::start_login(state.clone(), login_id.clone(), config) {
                Ok(()) => (Some(serde_json::json!({ "loginId": login_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A session obtained by signing in somewhere with a screen.
        //
        // Not the only way in: the CAPTCHA the forum's login form carries is
        // answered by the daemon itself (see backend/sneedchat/captcha.rs), so
        // a stored password works again. This stays for the case that one
        // cannot cover - the same service can ask for a browser fingerprint
        // check instead of a proof of work, and nothing headless can produce
        // one. The client opens the site's own login page in a browser window,
        // a person answers the verification there, and what comes back is the
        // session cookies - which is all the daemon ever wanted from a
        // password anyway.
        //
        // Takes the cookies as the header a browser would send: one string,
        // the shape the value already has wherever it came from.
        "setSneedChatCookies" => {
            let Some(raw) = p_str_opt(params, "cookies").filter(|c| !c.trim().is_empty()) else {
                return (None, Some("setSneedChatCookies requires \"cookies\"".to_string()));
            };
            let cookies: std::collections::BTreeMap<String, String> = raw
                .split(';')
                .filter_map(|pair| pair.split_once('='))
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .filter(|(k, v)| !k.is_empty() && !v.is_empty())
                .collect();
            if cookies.is_empty() {
                return (None, Some("those do not look like cookies".to_string()));
            }

            // Which account they belong to: the one named, or the only one
            // there is. A person with a single Sneedchat account should not
            // have to say which - and a person with several must.
            let existing = state.accounts.all_sneedchat();
            let named = p_str_opt(params, "accountId").and_then(|id| state.accounts.get_sneedchat(id));
            // Who the browser says just signed in. It is also how an account
            // is found when the window is the only thing that has ever known
            // this person's name - which, with the login form gone, it is.
            let signed_in_as = p_str_opt(params, "username").map(str::trim).filter(|u| !u.is_empty());
            let config = named
                .or_else(|| signed_in_as.and_then(|u| state.accounts.get_sneedchat(&format!("sneedchat:{u}"))))
                .or_else(|| match existing.len() {
                    1 => existing.first().cloned(),
                    _ => None,
                });
            let mut config = match (config, signed_in_as) {
                (Some(found), _) => found,
                // Nobody to attach this to, but the site said who it is - so
                // the account is made here rather than demanded first. This
                // is the whole of adding a Sneedchat account now: the form
                // that used to take a password cannot get anybody in.
                (None, Some(username)) => crate::accounts::SneedChatAccountConfig {
                    username: username.to_string(),
                    password: String::new(),
                    totp_secret: None,
                    host: backend::sneedchat::DEFAULT_ONION.to_string(),
                    tor_mode: "embedded".to_string(),
                    // Chosen on the add form before the window opened; an
                    // account that already exists keeps its own setting.
                    use_tor: p_bool(params, "useTor", false),
                    // Never strict at sign-in; the account store keeps an existing
                    // account's strict routing across a re-login.
                    strict_route: false,
                    proxy: None,
                    rooms: Vec::new(),
                    rooms_chosen: false,
                    display_name: None,
                    user_id: None,
                    cookies: Default::default(),
                },
                (None, None) => {
                    return (
                        None,
                        Some("could not tell who signed in - add the account first, then sign in again".to_string()),
                    )
                }
            };
            // Deliberately not renamed to match whoever the browser signed in
            // as: an existing account's id is derived from its name, so a
            // rename here would leave the old account behind and quietly
            // start a second one beside it.
            config.cookies = cookies;
            let account_id = config.account_id();
            if let Err(e) = state.accounts.add_sneedchat(config.clone()) {
                return (None, Some(format!("{e:#}")));
            }
            // Straight into a connection: the session is live now, and the
            // point of having just signed in is not to wait for a retry.
            backend::sneedchat::spawn(state.clone(), config);
            (Some(serde_json::json!({ "ok": true, "accountId": account_id })), None)
        }

        // What rooms the site has, read from the site rather than from a
        // list written into the client. Separate from setSneedChatRooms
        // because knowing which rooms exist and choosing which to join are
        // different acts - and a person may well want to see the catalogue
        // without changing anything.
        "listSneedChatRooms" => match p_str_opt(params, "accountId") {
            None => (None, Some("listSneedChatRooms requires \"accountId\"".to_string())),
            Some(id) => {
                // Whatever was read last, at once - and a fresh read started
                // behind it, which arrives as a sneedchatRooms event. Waiting
                // here would block this client's whole socket for the fifteen
                // seconds the site takes to answer through Tor and its gate.
                let cached = state.runtime.sneedchat_room_catalogue(id).unwrap_or_default();
                backend::sneedchat::refresh_rooms(state.clone(), id.to_string());
                (
                    Some(serde_json::json!({
                        "rooms": cached.iter().map(|r| serde_json::json!({ "id": r.id, "name": r.name })).collect::<Vec<_>>()
                    })),
                    None,
                )
            }
        },

        // Replaces the account's configured room list and reconnects it
        // immediately (rather than only on the next daemon restart) so a
        // freshly-added room shows up right away.
        "setSneedChatRooms" => match p_str_opt(params, "accountId") {
            None => (None, Some("no such account".to_string())),
            Some(id) => {
                let Some(rooms) = parse_sneedchat_rooms(params) else {
                    return (None, Some("setSneedChatRooms requires \"rooms\": [{\"id\":.., \"name\":..}, ...]".to_string()));
                };
                // Opens and closes only what changed, on the session the
                // account already has - see backend/sneedchat/live.rs.
                match backend::sneedchat::set_rooms(state, id, rooms) {
                    Ok(true) => (Some(ok_node()), None),
                    Ok(false) => (None, Some("no such account".to_string())),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
        },

        // How to start the web helper - moho's own binary, which carries
        // requests on Chromium's network stack for sites that admit only a
        // browser (see net/webhelper.rs). Sent by the client on every connect.
        "setWebHelper" => {
            let command: Vec<String> = params
                .get("command")
                .and_then(|c| c.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            if command.is_empty() {
                (None, Some("command must be a non-empty list".to_string()))
            } else if let Some(why) = crate::net::webhelper::helper_command_refusal(&command) {
                // The daemon starts whatever this names: only moho's own binary, as moho starts it (#346).
                tracing::warn!("setWebHelper refused: {why}");
                (None, Some(why))
            } else {
                crate::net::webhelper::set_command(command);
                (Some(ok_node()), None)
            }
        }

        // Where to keep the log as well as printing it - the frontend's cache
        // directory, named on every connect, so a daemon some earlier window
        // started (whose pipes went with it) still leaves its lines somewhere.
        "setLogFile" => match params.get("path").and_then(|p| p.as_str()).filter(|p| !p.is_empty()) {
            None => (None, Some("path must be a non-empty string".to_string())),
            Some(path) if !std::path::Path::new(path).is_absolute() => (None, Some("path must be absolute".to_string())),
            Some(path) => match crate::logfile::set(std::path::Path::new(path)) {
                Ok(()) => {
                    tracing::info!("logging to {path}");
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(format!("cannot write the log to {path}: {e}"))),
            },
        },

        // Where the servers of the person's own accounts are, for a frontend that otherwise refuses to fetch from this
        // machine and its network (see account_servers.rs).
        "accountServers" => (Some(serde_json::to_value(crate::account_servers::list(&state.accounts)).unwrap()), None),

        // What the person has to be told about the files on this computer, for a frontend that connected after the
        // "storageNotice" event was sent (see atrest.rs).
        "storageNotices" => (Some(crate::atrest::notices()), None),

        // The daemon-wide network settings: what routed means (moho's own Tor
        // or a SOCKS5 proxy of one's own), and whether everything is routed.
        "getNetSettings" => {
            let settings = crate::net::route::router().settings();
            (
                Some(serde_json::json!({ "torMode": settings.tor_mode, "proxy": settings.proxy, "tunnelAll": settings.tunnel_all })),
                None,
            )
        }

        // Changing them reconnects every connected account that the change
        // could move: the routed ones, or all of them when what changed is
        // whether everything is routed.
        "setNetSettings" => {
            let router = crate::net::route::router();
            let before = router.settings();
            let next = crate::net::route::NetSettings {
                tor_mode: p_str_opt(params, "torMode").map(String::from).unwrap_or_else(|| before.tor_mode.clone()),
                proxy: match p_str_opt(params, "proxy") {
                    Some(p) if !p.trim().is_empty() => Some(p.trim().to_string()),
                    Some(_) => None,
                    None => before.proxy.clone(),
                },
                tunnel_all: params.get("tunnelAll").and_then(|v| v.as_bool()).unwrap_or(before.tunnel_all),
            };
            if let Err(e) = router.set_settings(next.clone()).await {
                return (None, Some(format!("{e:#}")));
            }
            let everything = before.tunnel_all != next.tunnel_all;
            for account in state.runtime.list_accounts(state) {
                if account.state == "disconnected" || !(everything || account.use_tor || next.tunnel_all) {
                    continue;
                }
                respawn_account(state, &account.id);
            }
            state.events.emit("netSettings", serde_json::json!({ "torMode": next.tor_mode, "proxy": next.proxy, "tunnelAll": next.tunnel_all }));
            (Some(ok_node()), None)
        }

        // Where the window's own traffic should go: the SOCKS5 address when
        // everything is routed - started first if need be - and nothing
        // otherwise. The window points Chromium at it.
        "netTunnel" => {
            let router = crate::net::route::router();
            if !router.tunnel_all() {
                return (Some(serde_json::json!({ "tunnelAll": false })), None);
            }
            match router.ready(|_| {}).await {
                Ok((host, port)) => (Some(serde_json::json!({ "tunnelAll": true, "socks": format!("{host}:{port}") })), None),
                Err(e) => (Some(serde_json::json!({ "tunnelAll": true, "socks": null, "error": format!("{e:#}") })), None),
            }
        }

        // Where a strict account's media goes (#257): the SOCKS address of
        // the route - moho's own Tor through its loopback relay, or the proxy
        // the user named - whether or not everything is tunnelled. Asked by
        // the main process for the session it fetches strict media through;
        // an error is answered as such, and the window then loads nothing for
        // that account rather than loading it directly.
        "netRoute" => match crate::net::route::router().ready(|_| {}).await {
            Ok((host, port)) => (Some(serde_json::json!({ "socks": format!("{host}:{port}") })), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        },

        // One account's routing, in three positions: "clearnet", "service"
        // (the connection, and the media the daemon fetches for it) or
        // "strict" (that, and everything the window loads for it - #257).
        // Reconnected only when the connection's own route changes; strict
        // on or off is the window's business alone.
        "setAccountRoute" => {
            let Some(id) = p_str_opt(params, "accountId") else {
                return (None, Some("setAccountRoute requires \"accountId\"".to_string()));
            };
            let level = p_str(params, "level", "clearnet");
            if !matches!(level, "clearnet" | "service" | "strict") {
                return (None, Some(format!("\"{level}\" is not a routing level")));
            }
            let was = state.accounts.route_level_of(id);
            match state.accounts.set_route_level(id, level) {
                Ok(true) => {
                    state.accounts.mark_all_in_router(crate::net::route::router());
                    let tunnelled = |l: &Option<String>| l.as_deref().is_some_and(|l| l != "clearnet");
                    if tunnelled(&was) != (level != "clearnet") {
                        respawn_account(state, id);
                    }
                    (Some(ok_node()), None)
                }
                Ok(false) => (None, Some("no such account".to_string())),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // One account's switch, on any service. Reconnected at once, so the
        // change is the connection rather than a setting waiting for one.
        "setAccountRouted" => {
            let Some(id) = p_str_opt(params, "accountId") else {
                return (None, Some("setAccountRouted requires \"accountId\"".to_string()));
            };
            match state.accounts.set_routed(id, p_bool(params, "enabled", false)) {
                Ok(true) => {
                    state.accounts.mark_all_in_router(crate::net::route::router());
                    respawn_account(state, id);
                    (Some(ok_node()), None)
                }
                Ok(false) => (None, Some("no such account".to_string())),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Drops the shared embedded Tor client, forcing a fresh bootstrap
        // (and thus fresh circuits) on next use - keeps the on-disk
        // consensus/guard cache, so this is fast. Every Sneedchat account
        // is re-spawned afterward since a room connection already holds its
        // own clone of the old client and won't pick up the new one on its
        // own (see TorManager::restart's doc comment).
        "regenerateTorCircuit" => {
            state.tor.restart().await;
            reconnect_routed(state);
            (Some(ok_node()), None)
        }

        // Like regenerateTorCircuit, but also wipes the on-disk cache/state
        // dirs first, forcing a full cold bootstrap (can take up to a
        // minute) instead of reusing cached guards/consensus data.
        "restartTorFromScratch" => {
            let (cache_dir, state_dir) = state.tor.cache_dirs();
            for dir in [&cache_dir, &state_dir] {
                if dir.exists() {
                    if let Err(e) = std::fs::remove_dir_all(dir) {
                        return (None, Some(format!("failed to clear {}: {e}", dir.display())));
                    }
                }
            }
            state.tor.restart().await;
            reconnect_routed(state);
            (Some(ok_node()), None)
        }

        // Login (homeserver reachability + m.login.password) can take a
        // moment - same async-kickoff shape as addSneedChatAccount, with
        // progress/result arriving via matrixLoginStatus/matrixLoginResult
        // events (see backend/matrix/mod.rs's start_login).
        "addMatrixAccount" => {
            let (homeserver_url, username, password) = match (p_str_opt(params, "homeserverUrl"), p_str_opt(params, "userId"), p_str_opt(params, "password")) {
                (Some(h), Some(u), Some(p)) => (h.to_string(), u.to_string(), p.to_string()),
                _ => return (None, Some("addMatrixAccount requires \"homeserverUrl\", \"userId\" and \"password\"".to_string())),
            };
            let existing_id = format!("matrix:{username}");
            let route = match capture_sign_in_route(state, "matrix", params, Some(&existing_id)).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("matrix-login-{}", crate::model::next_message_id());
            backend::matrix::start_login(state.clone(), login_id.clone(), homeserver_url, username, password, route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Signing in with a short code, for a homeserver whose accounts live
        // with an OAuth provider rather than with itself. Nothing here takes
        // a password, which is the point: the approval happens in a browser
        // the person is already signed in to.
        // Signing in by QR code: moho shows the code, the person's phone
        // scans it and approves - see backend/matrix/qrlogin.rs.
        "addMatrixAccountQr" => {
            let Some(homeserver_url) = p_str_opt(params, "homeserverUrl") else {
                return (None, Some("addMatrixAccountQr requires \"homeserverUrl\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "matrix", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("matrix-qr-{}", crate::model::next_message_id());
            backend::matrix::start_qr_login(state.clone(), login_id.clone(), homeserver_url.to_string(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // The two digits the phone shows, for a QR sign-in waiting on them.
        "confirmMatrixQrCode" => {
            let (Some(login_id), Some(code)) = (p_str_opt(params, "loginId"), params.get("code").and_then(|v| v.as_u64())) else {
                return (None, Some("confirmMatrixQrCode requires \"loginId\" and \"code\"".to_string()));
            };
            match backend::matrix::confirm_check_code(login_id, code.min(255) as u8) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "addMatrixAccountDeviceCode" => {
            let Some(homeserver_url) = p_str_opt(params, "homeserverUrl") else {
                return (None, Some("addMatrixAccountDeviceCode requires \"homeserverUrl\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "matrix", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("matrix-device-{}", crate::model::next_message_id());
            backend::matrix::start_device_login(state.clone(), login_id.clone(), homeserver_url.to_string(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Whether that door is open here at all, so a client can offer it
        // only where it will work rather than after it has failed.
        "matrixAuthMetadata" => {
            let Some(homeserver_url) = p_str_opt(params, "homeserverUrl") else {
                return (None, Some("matrixAuthMetadata requires \"homeserverUrl\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "matrix-lookup", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let routed = route.routed();
            let resolved = match backend::matrix::http::resolve_homeserver_routed(homeserver_url, routed).await {
                Ok(v) => v,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            match backend::matrix::oidc::auth_metadata(&resolved, routed).await {
                Ok(Some(m)) => (
                    Some(serde_json::json!({
                        "delegated": true,
                        "issuer": m.issuer,
                        "accountManagementUri": m.account_management_uri,
                        // Whether a QR sign-in can work here: the server says it
                        // keeps sign-in mailboxes (MSC4108).
                        "qr": backend::matrix::qrlogin::advertises_qr(&resolved, routed).await,
                    })),
                    None,
                ),
                Ok(None) => (Some(serde_json::json!({ "delegated": false })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Making one, rather than signing in to one that exists. Reports
        // through the same events a login does, so a client that can follow a
        // sign-in follows this with nothing new.
        "registerMatrixAccount" => {
            let (homeserver_url, username, password) = match (p_str_opt(params, "homeserverUrl"), p_str_opt(params, "username"), p_str_opt(params, "password")) {
                (Some(h), Some(u), Some(p)) => (h.to_string(), u.to_string(), p.to_string()),
                _ => return (None, Some("registerMatrixAccount requires \"homeserverUrl\", \"username\" and \"password\"".to_string())),
            };
            let route = match capture_sign_in_route(state, "matrix", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            // Optional, and optional is the whole point: a homeserver open to
            // the world asks for nothing, and one that is not hands out an
            // invitation token instead. Sent only where the server's own
            // flows ask for it.
            let token = p_str_opt(params, "registrationToken").map(str::trim).filter(|t| !t.is_empty()).map(|t| t.to_string());
            let login_id = format!("matrix-register-{}", crate::model::next_message_id());
            backend::matrix::start_registration(state.clone(), login_id.clone(), homeserver_url, username, password, token, route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // What the homeserver wants before it will make an account, asked
        // before anything is typed - the registration counterpart of
        // `matrixLoginFlows`. `open` false means it takes no new accounts at
        // all, which is worth saying out loud rather than discovering on
        // submit.
        "matrixRegistrationFlows" => {
            let Some(homeserver_url) = p_str_opt(params, "homeserverUrl") else {
                return (None, Some("matrixRegistrationFlows requires \"homeserverUrl\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "matrix-lookup", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            match backend::matrix::registration_flows(homeserver_url, route.routed()).await {
                Ok((open, needs_token, wants)) => (
                    Some(serde_json::json!({ "open": open, "needsToken": needs_token, "wants": wants })),
                    None,
                ),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // How a homeserver lets people sign in, asked before anything is
        // typed: a server offering only SSO has no password to take, and a
        // form demanding one there is a form nobody can complete.
        "matrixLoginFlows" => {
            let Some(homeserver_url) = p_str_opt(params, "homeserverUrl") else {
                return (None, Some("matrixLoginFlows requires \"homeserverUrl\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "matrix-lookup", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            match backend::matrix::login_flows(homeserver_url, route.routed()).await {
                Ok(flows) => (Some(serde_json::json!({ "flows": flows })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Signing in through the homeserver's own web login. Answers with the
        // login id straight away; the URL to open arrives as a status event a
        // moment later, once the port it has to point at exists.
        "addMatrixAccountSso" => {
            let Some(homeserver_url) = p_str_opt(params, "homeserverUrl") else {
                return (None, Some("addMatrixAccountSso requires \"homeserverUrl\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "matrix", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("matrix-login-{}", crate::model::next_message_id());
            backend::matrix::start_sso_login(
                state.clone(),
                login_id.clone(),
                homeserver_url.to_string(),
                p_str_opt(params, "provider").map(|s| s.to_string()),
                route,
            );
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Adds a Kick account, signed in or not.
        //
        // The token is optional and that is the interesting part: Kick's chat
        // is public, so an account with no credential reads every channel it
        // is pointed at. Somebody who only wants to watch never has to sign in
        // at all, and one who does gets sending and their subscriber emotes.
        //
        // Synchronous, unlike Discord's and Matrix's logins: there is nothing
        // to wait for. The browser window already did the signing in (see
        // moho's browser-login), so all this does is check who the token
        // belongs to and start the connection.
        // Adding a Steam account takes place over time, because Steam may ask
        // for something from the person's phone: this answers with an id and
        // the rest is events - see backend/steam/login.rs.
        "addSteamAccount" => {
            let (Some(username), Some(password)) = (p_str_opt(params, "username"), p_str_opt(params, "password")) else {
                return (None, Some("addSteamAccount requires \"username\" and \"password\"".to_string()));
            };
            let existing_id = format!("steam:{}", username.trim().to_lowercase());
            let route = match capture_sign_in_route(state, "steam", params, Some(&existing_id)).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("steam-{}", crate::model::next_message_id());
            backend::steam::login::start(state.clone(), login_id.clone(), username.to_string(), password.to_string(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // The same by scanning a code with the Steam app on a phone: nothing is typed.
        "addSteamAccountQr" => {
            let route = match capture_sign_in_route(state, "steam", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("steam-{}", crate::model::next_message_id());
            backend::steam::login::start_qr(state.clone(), login_id.clone(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Adding a Twitch account that only reads: no sign-in, nothing to
        // wait for. Twitch's chat is public, so an anonymous reader sees every
        // channel it is pointed at, and one that signs in later gets to send.
        "addTwitchAccount" => {
            let route = match capture_sign_in_route(state, "twitch", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let config = crate::accounts::TwitchAccountConfig {
                anonymous: true,
                use_tor: route.use_tor(),
                ..Default::default()
            };
            match state.accounts.add_twitch(config) {
                Ok(saved) => {
                    backend::twitch::spawn(state.clone(), saved.clone());
                    (Some(serde_json::json!({ "accountId": saved.account_id() })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Signing in to Twitch takes place over time - the person approves a
        // code on twitch.tv - so this answers with an id and the rest is
        // events: see backend/twitch/login.rs.
        "startTwitchLogin" => {
            let route = match capture_sign_in_route(state, "twitch", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("twitch-{}", crate::model::next_message_id());
            backend::twitch::login::start(state.clone(), login_id.clone(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // The form was closed with a sign-in still waiting.
        "cancelTwitchLogin" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::twitch::login::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        // The window's answer to a request for an integrity token, which
        // Twitch sometimes demands before it will give a stream's address and
        // which only a real page on twitch.tv can make. See playback.rs.
        "provideTwitchIntegrity" => {
            let Some(request_id) = p_str_opt(params, "requestId") else {
                return (None, Some("provideTwitchIntegrity requires \"requestId\"".to_string()));
            };
            let outcome = match (p_str_opt(params, "token"), params.get("expiration").and_then(|v| v.as_i64())) {
                (Some(token), Some(expiration)) if !token.is_empty() => Ok((token.to_string(), expiration)),
                _ => Err(p_str_opt(params, "error").unwrap_or("no token").to_string()),
            };
            (Some(serde_json::json!({ "accepted": backend::twitch::playback::provide_integrity(request_id, outcome) })), None)
        }

        // The `auth-token` of a twitch.tv session, for playing a stream as
        // the person who signed in (their Turbo, their subscriptions). Sent
        // here by the window's sign-in page and by nothing else; an empty one
        // forgets it.
        // The twitch.tv session the sign-in window saw while the person signed in there, handed to the sign-in
        // that is waiting for them to approve its code, so one action gives the account both.
        "setTwitchLoginWebToken" => {
            let (Some(login_id), Some(token)) = (p_str_opt(params, "loginId"), p_str_opt(params, "token")) else {
                return (None, Some("setTwitchLoginWebToken requires \"loginId\" and \"token\"".to_string()));
            };
            if backend::twitch::login::set_web_token(login_id, token) {
                (Some(ok_node()), None)
            } else {
                (None, Some("no Twitch sign-in is waiting".to_string()))
            }
        }

        "setTwitchWebToken" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("setTwitchWebToken requires \"accountId\"".to_string()));
            };
            let token = p_str_opt(params, "token").unwrap_or("").trim().to_string();
            match state.accounts.mutate_twitch(account_id, |a| a.web_token = token.clone()) {
                Ok(true) => (Some(ok_node()), None),
                Ok(false) => (None, Some("no such Twitch account".to_string())),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Opens the channels a Twitch account follows: the ones on air now, or
        // all of them up to two hundred. Joined one at a time by the
        // connection, which paces them to what Twitch allows; this answers
        // with how many were asked for.
        "syncTwitchFollows" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("syncTwitchFollows requires \"accountId\"".to_string()));
            };
            let Some(cfg) = state.accounts.get_twitch(account_id).filter(|a| a.is_signed_in()) else {
                return (None, Some("sign in to Twitch from Accounts to see the channels you follow".to_string()));
            };
            let live_only = params.get("liveOnly").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(sender) = state.runtime.twitch_sender(account_id) else {
                return (None, Some("that Twitch account is not connected".to_string()));
            };
            let http = match backend::twitch::client() {
                Ok(c) => c,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            let who = backend::twitch::helix::Caller { root: backend::twitch::helix::API_ROOT, client_id: backend::twitch::auth::CLIENT_ID, token: &cfg.access_token };
            match backend::twitch::helix::followed(&http, &who, &cfg.user_id, live_only, 200).await {
                Ok(logins) => {
                    let mut added: Vec<String> = Vec::new();
                    let _ = state.accounts.mutate_twitch(account_id, |a| {
                        for login in &logins {
                            if !a.channels.contains(login) {
                                a.channels.push(login.clone());
                                added.push(login.clone());
                            }
                        }
                    });
                    let count = added.len();
                    for login in &added {
                        state.runtime.ensure_buffer(state, account_id, login, "channel");
                        if state.runtime.demand_register(state, account_id, login) {
                            let _ = sender.send(backend::twitch::Command::Connect(login.clone(), None));
                        }
                    }
                    if !added.is_empty() {
                        let (state, account_id) = (state.clone(), account_id.to_string());
                        tokio::spawn(async move {
                            backend::twitch::stream::refresh(&state, &account_id, &added).await;
                        });
                    }
                    (Some(serde_json::json!({ "count": count })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Something a moderator does to a Twitch channel from a menu: remove a
        // message, time somebody out, ban them, let them back. The slash
        // commands do the same through the composer (backend/twitch/moderation.rs).
        "twitchModerate" => {
            use backend::twitch::moderation::Action;
            let (Some(buffer_id), Some(kind)) = (p_str_opt(params, "bufferId"), p_str_opt(params, "action")) else {
                return (None, Some("twitchModerate requires \"bufferId\" and \"action\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("twitch:")) else {
                return (None, Some("that is not a Twitch channel".to_string()));
            };
            let login = p_str_opt(params, "login").unwrap_or("").trim().trim_start_matches('@').to_lowercase();
            let reason = p_str_opt(params, "reason").unwrap_or("").to_string();
            let action = match kind {
                "delete" => Action::Delete { message_id: p_str_opt(params, "messageId").map(str::to_string) },
                "timeout" => Action::Timeout { user: login, seconds: params.get("seconds").and_then(|v| v.as_u64()).unwrap_or(600), reason },
                "ban" => Action::Ban { user: login, reason },
                "unban" => Action::Unban { user: login },
                "block" => Action::Block { user: login },
                "unblock" => Action::Unblock { user: login },
                "shoutout" => Action::Shoutout { user: login },
                other => return (None, Some(format!("no Twitch moderation action called {other}"))),
            };
            let Some(sender) = state.runtime.twitch_sender(&buffer.account_id) else {
                return (None, Some("that Twitch account is not connected".to_string()));
            };
            let (respond, answer) = tokio::sync::oneshot::channel();
            let command = backend::twitch::Command::Act { channel: buffer.name.clone(), action, target_id: p_str_opt(params, "userId").map(str::to_string), respond };
            if sender.send(command).is_err() {
                return (None, Some("that Twitch account is not connected".to_string()));
            }
            match tokio::time::timeout(std::time::Duration::from_secs(30), answer).await {
                Ok(Ok(Ok(done))) => (Some(serde_json::json!({ "done": done })), None),
                Ok(Ok(Err(e))) => (None, Some(e)),
                Ok(Err(_)) => (None, Some("the Twitch connection dropped".to_string())),
                Err(_) => (None, Some("Twitch took too long to answer".to_string())),
            }
        }

        // A Twitch channel's recent past, from the third-party service the
        // window was told it may ask (Settings, Twitch). Twitch keeps no
        // history of its own; see backend/twitch/history.rs.
        "twitchRecentMessages" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("twitchRecentMessages requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("twitch:")) else {
                return (None, Some("that is not a Twitch channel".to_string()));
            };
            match backend::twitch::history::load(state, &buffer.account_id, &buffer.name, backend::twitch::history::ROOT).await {
                Ok(read) => (Some(serde_json::json!({ "read": read })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The code Steam asked for, for a sign-in that is waiting on one.
        "submitSteamGuardCode" => {
            let (Some(login_id), Some(code)) = (p_str_opt(params, "loginId"), p_str_opt(params, "code")) else {
                return (None, Some("submitSteamGuardCode requires \"loginId\" and \"code\"".to_string()));
            };
            match backend::steam::login::submit_code(login_id, code) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Signing in to Telegram takes place over time - Telegram sends a code, and may then ask for the account's
        // cloud password - so this answers with an id and the rest is events: see backend/telegram/login.rs.
        "addTelegramAccount" => {
            let (Some(api_id), Some(api_hash), Some(phone)) = (params.get("apiId").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))), p_str_opt(params, "apiHash"), p_str_opt(params, "phone")) else {
                return (None, Some("addTelegramAccount requires \"apiId\", \"apiHash\" and \"phone\"".to_string()));
            };
            let Ok(api_id) = i32::try_from(api_id) else {
                return (None, Some("that api_id is not a number Telegram would have given".to_string()));
            };
            let route = match capture_sign_in_route(state, "telegram", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("telegram-{}", crate::model::next_message_id());
            backend::telegram::login::start(state.clone(), login_id.clone(), api_id, api_hash.trim().to_string(), phone.to_string(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Fluxer's guild settings and moderation answer to the same calls, in the same shapes (backend/fluxer/manage.rs).
        "stoatManage" | "getStoatPowers" | "moderateStoatMember" | "setStoatMemberRole" | "createStoatInvite" if p_str_opt(params, "bufferId").is_some_and(|b| b.starts_with("fluxer:")) => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)) else {
                return (None, Some(format!("{method} requires a known \"bufferId\"")));
            };
            let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            let user = p_str_opt(params, "userId").unwrap_or("");
            let done = match method {
                "stoatManage" => {
                    return match backend::fluxer::manage::run(&handle, &buffer, p_str(params, "action", ""), params).await {
                        Ok(answer) => (Some(answer), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                "getStoatPowers" => return (Some(backend::fluxer::moderation::powers(&handle, &buffer)), None),
                "createStoatInvite" => {
                    return match backend::fluxer::moderation::invite(&handle, &buffer).await {
                        Ok(link) => (Some(serde_json::json!({ "link": link })), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                "moderateStoatMember" => backend::fluxer::moderation::moderate(&handle, &buffer, user, p_str(params, "action", ""), params.get("minutes").and_then(|v| v.as_i64()), p_str_opt(params, "reason")).await,
                _ => backend::fluxer::moderation::set_role(&handle, &buffer, user, p_str(params, "roleId", ""), p_bool(params, "give", true)).await,
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Looking after the Stoat server a conversation is in (backend/stoat/manage.rs): one call, with the action to run.
        "stoatManage" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("stoat:")) else {
                return (None, Some("stoatManage requires a Stoat \"bufferId\"".to_string()));
            };
            let Some(handle) = state.runtime.stoat_handle(&buffer.account_id) else {
                return (None, Some("that Stoat account is not connected".to_string()));
            };
            match backend::stoat::manage::run(&handle, &buffer, p_str(params, "action", ""), params).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What a Stoat account may do to a server's members, and doing it; and an invite to the server.
        "getStoatPowers" | "moderateStoatMember" | "setStoatMemberRole" | "createStoatInvite" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("stoat:")) else {
                return (None, Some(format!("{method} requires a Stoat \"bufferId\"")));
            };
            let Some(handle) = state.runtime.stoat_handle(&buffer.account_id) else {
                return (None, Some("that Stoat account is not connected".to_string()));
            };
            let user = p_str_opt(params, "userId").unwrap_or("");
            let done = match method {
                "getStoatPowers" => return (Some(backend::stoat::moderation::powers(&handle, &buffer)), None),
                "createStoatInvite" => {
                    let web = state.accounts.get_stoat(&buffer.account_id).map(|a| a.instance).unwrap_or_default();
                    return match backend::stoat::moderation::invite(&handle, &buffer, &handle.instance.app.clone().unwrap_or(web)).await {
                        Ok(link) => (Some(serde_json::json!({ "link": link })), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    };
                }
                "moderateStoatMember" => backend::stoat::moderation::moderate(&handle, &buffer, user, p_str(params, "action", ""), params.get("minutes").and_then(|v| v.as_i64()), p_str_opt(params, "reason")).await,
                _ => backend::stoat::moderation::set_role(&handle, &buffer, user, p_str(params, "roleId", ""), p_bool(params, "give", true)).await,
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A Stoat call: the token and address of the media server to join (what is done with them is the window's, as for
        // a Matrix call on a media server), and who is in each channel's call.
        // Fluxer's calls answer to Stoat's calls (the window joins both on LiveKit the same way), and two of their own:
        // leaving, which Fluxer wants said on the gateway, and saying the microphone, camera and screen.
        "declineStoatCall" | "joinStoatCall" | "leaveFluxerCall" | "fluxerVoiceState" | "fluxerStreamPreview" if p_str_opt(params, "bufferId").is_some_and(|b| b.starts_with("fluxer:")) => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)) else {
                return (None, Some(format!("{method} requires a known \"bufferId\"")));
            };
            let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            match method {
                "declineStoatCall" => match backend::fluxer::voice::decline(state, &handle, &buffer).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                "joinStoatCall" => {
                    if let Some(why) = crate::net::route::router().call_refusal(&buffer.account_id) {
                        return (None, Some(why));
                    }
                    let prefs = state.voice_prefs.get();
                    match backend::fluxer::voice::join(&handle, &buffer, p_bool(params, "video", false), prefs.mic_muted, prefs.deafened).await {
                        Ok(joined) => (Some(joined), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                "leaveFluxerCall" => {
                    backend::fluxer::voice::leave(&handle);
                    (Some(ok_node()), None)
                }
                "fluxerStreamPreview" => {
                    let Some(user) = p_str_opt(params, "userId") else {
                        return (None, Some("fluxerStreamPreview requires \"userId\"".to_string()));
                    };
                    match backend::fluxer::voice::stream_preview(&handle, &buffer, user).await {
                        Ok(url) => (Some(serde_json::json!({ "url": url })), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                _ => {
                    // The microphone and hearing are the voice buttons', which this daemon holds; the window says the rest.
                    let prefs = state.voice_prefs.get();
                    backend::fluxer::voice::set_state(&handle, prefs.mic_muted, prefs.deafened, p_bool(params, "camera", false), p_bool(params, "screen", false));
                    (Some(ok_node()), None)
                }
            }
        }
        "listStoatVoice" if p_str_opt(params, "accountId").is_some_and(|a| a.starts_with("slack:")) => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.slack_handle(a)) else {
                return (Some(serde_json::json!({})), None);
            };
            let map: serde_json::Map<String, serde_json::Value> = backend::slack::huddles::all_members(state, &handle).into_iter().collect();
            (Some(serde_json::Value::Object(map)), None)
        }
        "listStoatVoice" if p_str_opt(params, "accountId").is_some_and(|a| a.starts_with("mattermost:")) => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.mattermost_handle(a)) else {
                return (None, Some("listStoatVoice requires a connected \"accountId\"".to_string()));
            };
            let map: serde_json::Map<String, serde_json::Value> = backend::mattermost::calls::all_members(state, &handle).into_iter().collect();
            (Some(serde_json::Value::Object(map)), None)
        }
        "listStoatVoice" if p_str_opt(params, "accountId").is_some_and(|a| a.starts_with("fluxer:")) => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.fluxer_handle(a)) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            let channels: Vec<String> = handle.voice.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
            let out: serde_json::Map<String, serde_json::Value> = channels
                .into_iter()
                .filter_map(|c| backend::fluxer::messages::buffer_of(state, &handle.account_id, &c).map(|b| (b.id, serde_json::Value::Array(backend::fluxer::voice::voice_members(&handle, &c)))))
                .collect();
            (Some(serde_json::Value::Object(out)), None)
        }

        "declineStoatCall" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("stoat:")) else {
                return (None, Some("declineStoatCall requires a Stoat \"bufferId\"".to_string()));
            };
            let Some(handle) = state.runtime.stoat_handle(&buffer.account_id) else {
                return (None, Some("that Stoat account is not connected".to_string()));
            };
            match backend::stoat::voice::decline(state, &handle, &buffer).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "joinStoatCall" | "listStoatVoice" => {
            if method == "listStoatVoice" {
                let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.stoat_handle(a)) else {
                    return (None, Some("listStoatVoice requires a connected Stoat \"accountId\"".to_string()));
                };
                let channels: Vec<String> = handle.world.lock().unwrap_or_else(|e| e.into_inner()).voice.keys().cloned().collect();
                let out: serde_json::Map<String, serde_json::Value> = channels
                    .into_iter()
                    .filter_map(|c| backend::stoat::messages::buffer_of(state, &handle.account_id, &c).map(|b| (b.id, serde_json::Value::Array(backend::stoat::events::voice_members(&handle, &c)))))
                    .collect();
                return (Some(serde_json::Value::Object(out)), None);
            }
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("stoat:")) else {
                return (None, Some("joinStoatCall requires a Stoat \"bufferId\"".to_string()));
            };
            let Some(handle) = state.runtime.stoat_handle(&buffer.account_id) else {
                return (None, Some("that Stoat account is not connected".to_string()));
            };
            if let Some(why) = crate::net::route::router().call_refusal(&buffer.account_id) {
                return (None, Some(why));
            }
            match backend::stoat::voice::join(&handle, &buffer).await {
                Ok(joined) => (Some(joined), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Stoat's friends: who has asked, answering, asking, and blocking.
        // Fluxer's are the same shape, and answer to the same names.
        "stoatFriendRequests" | "answerStoatFriendRequest" | "addStoatFriend" | "stoatBlock" if p_str_opt(params, "accountId").is_some_and(|a| a.starts_with("fluxer:")) => {
            let Some(handle) = p_str_opt(params, "accountId").and_then(|a| state.runtime.fluxer_handle(a)) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            let user = p_str_opt(params, "userId").unwrap_or("");
            let done = match method {
                "stoatFriendRequests" => return (Some(backend::fluxer::people::page(&handle)), None),
                "answerStoatFriendRequest" => backend::fluxer::people::answer_friend(state, &handle, user, p_bool(params, "accept", true)).await,
                "addStoatFriend" => backend::fluxer::people::add_friend(&handle, p_str(params, "username", "")).await,
                _ => backend::fluxer::people::block(state, &handle, user, p_bool(params, "block", true)).await,
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }
        "stoatFriendRequests" | "answerStoatFriendRequest" | "addStoatFriend" | "stoatBlock" => {
            let Some(handle) = p_str_opt(params, "accountId").filter(|a| a.starts_with("stoat:")).and_then(|a| state.runtime.stoat_handle(a)) else {
                return (None, Some(format!("{method} requires a connected Stoat \"accountId\"")));
            };
            let user = p_str_opt(params, "userId").unwrap_or("");
            let done = match method {
                "stoatFriendRequests" => return (Some(backend::stoat::people::page(&handle)), None),
                "answerStoatFriendRequest" => backend::stoat::people::answer_friend(state, &handle, user, p_bool(params, "accept", true)).await,
                "addStoatFriend" => backend::stoat::people::add_friend(&handle, p_str(params, "username", "")).await,
                _ => backend::stoat::people::block(state, &handle, user, p_bool(params, "block", true)).await,
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The same sign-in without a number: a QR code to scan with Telegram on a phone that is signed in already.
        "addTelegramAccountQr" => {
            let (Some(api_id), Some(api_hash)) = (params.get("apiId").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))), p_str_opt(params, "apiHash")) else {
                return (None, Some("addTelegramAccountQr requires \"apiId\" and \"apiHash\"".to_string()));
            };
            let Ok(api_id) = i32::try_from(api_id) else {
                return (None, Some("that api_id is not a number Telegram would have given".to_string()));
            };
            let route = match capture_sign_in_route(state, "telegram", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("telegram-{}", crate::model::next_message_id());
            backend::telegram::login::start_qr(state.clone(), login_id.clone(), api_id, api_hash.trim().to_string(), route);
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Signing in to Stoat: an id now and the rest as events (backend/stoat/login.rs). The instance is optional and
        // is the official one when it is left out.
        "addStoatAccount" | "addStoatAccountToken" => {
            let instance = p_str(params, "instance", "").to_string();
            let route = match capture_sign_in_route(state, "stoat", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("stoat-{}", crate::model::next_message_id());
            if method == "addStoatAccount" {
                let (Some(email), Some(password)) = (p_str_opt(params, "email"), p_str_opt(params, "password")) else {
                    return (None, Some("addStoatAccount requires \"email\" and \"password\"".to_string()));
                };
                backend::stoat::login::start(state.clone(), login_id.clone(), instance, email.to_string(), password.to_string(), route);
            } else {
                let Some(token) = p_str_opt(params, "token") else {
                    return (None, Some("addStoatAccountToken requires \"token\"".to_string()));
                };
                backend::stoat::login::start_token(state.clone(), login_id.clone(), instance, token.to_string(), route);
            }
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Signing in to Fluxer: an id now and the rest as events (backend/fluxer/login.rs). The instance is optional and
        // is the official one when it is left out.
        "addFluxerAccount" | "addFluxerAccountToken" => {
            let instance = p_str(params, "instance", "").to_string();
            let route = match capture_sign_in_route(state, "fluxer", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("fluxer-{}", crate::model::next_message_id());
            match method {
                "addFluxerAccount" => {
                    let (Some(login), Some(password)) = (p_str_opt(params, "login"), p_str_opt(params, "password")) else {
                        return (None, Some("addFluxerAccount requires \"login\" and \"password\"".to_string()));
                    };
                    backend::fluxer::login::start(state.clone(), login_id.clone(), instance, login.to_string(), password.to_string(), route);
                }
                _ => {
                    let Some(token) = p_str_opt(params, "token") else {
                        return (None, Some("addFluxerAccountToken requires \"token\"".to_string()));
                    };
                    backend::fluxer::login::start_token(state.clone(), login_id.clone(), instance, token.to_string(), route);
                }
            }
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Signing in to a Mattermost server: an id now and the rest as events (backend/mattermost/login.rs). A password
        // (with a code if the account has a second factor), a personal access token, or the session the server's own
        // sign-in page left (`madeHere`, from the window's sign-in window, for single sign-on).
        "addMattermostAccount" | "addMattermostAccountToken" => {
            let server = p_str(params, "server", "").to_string();
            let route = match capture_sign_in_route(state, "mattermost", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let login_id = format!("mattermost-{}", crate::model::next_message_id());
            if method == "addMattermostAccount" {
                let (Some(login), Some(password)) = (p_str_opt(params, "login"), p_str_opt(params, "password")) else {
                    return (None, Some("addMattermostAccount requires \"login\" and \"password\"".to_string()));
                };
                backend::mattermost::login::start(state.clone(), login_id.clone(), server, login.to_string(), password.to_string(), route);
            } else {
                let Some(token) = p_str_opt(params, "token") else {
                    return (None, Some("addMattermostAccountToken requires \"token\"".to_string()));
                };
                backend::mattermost::login::start_token(state.clone(), login_id.clone(), server, token.to_string(), p_bool(params, "madeHere", false), route);
            }
            (Some(serde_json::json!({ "loginId": login_id })), None)
        }

        // Adding a Slack account: the session Slack's sign-in page left in the window (a token and the `d` cookie, for each
        // workspace signed in to), or a Slack app's user token and its app token pasted (backend/slack/login.rs). Checked with Slack before it is kept.
        "addSlackAccount" => {
            let Some(token) = p_str_opt(params, "token") else {
                return (None, Some("addSlackAccount requires \"token\"".to_string()));
            };
            let route = match capture_sign_in_route(state, "slack", params, p_str_opt(params, "accountId")).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            match backend::slack::login::add(state, token, p_str(params, "cookie", ""), p_str(params, "appToken", ""), p_str_opt(params, "url"), &route).await {
                Ok(saved) => {
                    if let Err(e) = backend::slack::workspaces::signed_in(state, &saved, p_str(params, "jar", "")) {
                        return (None, Some(format!("{e:#}")));
                    }
                    let account = crate::accounts::slack_account_to_json(&saved, "connecting");
                    backend::slack::spawn(state.clone(), saved);
                    (Some(serde_json::json!({ "account": account })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The server's own search, from the conversation's search box: in this conversation, or everywhere on the server.
        // Mattermost's `from:`, `in:`, `on:`, `before:` and `after:` are the server's to read.
        "searchMattermostMessages" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("mattermost:")) else {
                return (None, Some("searchMattermostMessages requires a Mattermost \"bufferId\"".to_string()));
            };
            let Some(handle) = state.runtime.mattermost_handle(&buffer.account_id) else {
                return (None, Some("that Mattermost account is not connected".to_string()));
            };
            let everywhere = p_str(params, "scope", "room") == "account";
            match backend::mattermost::extra::search(state, &handle, (!everywhere).then_some(&buffer), p_str(params, "query", ""), p_i64(params, "limit", 25) as usize).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Slack's own search (search.messages), which reads `in:`, `from:`, `has:`, `before:`, `after:` itself.
        "searchSlackMessages" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("slack:")) else {
                return (None, Some("searchSlackMessages requires a Slack \"bufferId\"".to_string()));
            };
            let Some(handle) = state.runtime.slack_handle(&buffer.account_id) else {
                return (None, Some("that Slack account is not connected".to_string()));
            };
            let everywhere = p_str(params, "scope", "room") == "account";
            match backend::slack::extra::search(state, &handle, (!everywhere).then_some(&buffer), p_str(params, "query", ""), p_i64(params, "limit", 25) as usize).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Slack's own verbs (backend/slack): one call, with what to do. `signOut` works on an account that is not connected
        // too (its session may be what is wrong).
        "slack" => {
            let action = p_str(params, "action", "");
            let buffer = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("slack:"));
            let account = buffer.as_ref().map(|b| b.account_id.clone()).or_else(|| p_str_opt(params, "accountId").map(str::to_string)).unwrap_or_default();
            // The account's own choices here, kept in its record (connected or not).
            if action == "options" || action == "setOptions" {
                if action == "setOptions" {
                    let unfurl = params.get("unfurl").and_then(|v| v.as_bool());
                    let dnd = params.get("dndMinutes").and_then(|v| v.as_i64());
                    if let Err(e) = state.accounts.mutate_slack(&account, |a| {
                        if let Some(u) = unfurl {
                            a.unfurl = u;
                        }
                        if let Some(m) = dnd {
                            a.dnd_minutes = m.clamp(0, 60 * 24 * 7);
                        }
                    }) {
                        return (None, Some(format!("{e:#}")));
                    }
                }
                let Some(a) = state.accounts.get_slack(&account) else {
                    return (None, Some("no such Slack account".to_string()));
                };
                return (Some(serde_json::json!({ "unfurl": a.unfurl, "dndMinutes": a.dnd_minutes, "method": a.method, "url": a.url, "team": a.team_name, "enterprise": a.enterprise_id, "username": a.username, "routed": a.use_tor })), None);
            }
            if action == "signOut" {
                let Some(config) = state.accounts.get_slack(&account) else {
                    return (None, Some("no such Slack account".to_string()));
                };
                return match backend::slack::login::sign_out(&config).await {
                    Ok(()) => {
                        state.runtime.reset_connection(&account);
                        state.runtime.clear_slack_handle(&account);
                        state.runtime.set_conn_state(state, &account, crate::runtime::ConnState::AuthFailed, Some("Signed out of Slack. Sign in again from Accounts."));
                        (Some(ok_node()), None)
                    }
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            let Some(handle) = state.runtime.slack_handle(&account).filter(|_| account.starts_with("slack:")) else {
                return (None, Some("that Slack account is not connected".to_string()));
            };
            let answer: anyhow::Result<serde_json::Value> = async {
                use backend::slack::manage;
                Ok(match action {
                    "directory" => serde_json::json!({ "channels": manage::directory(&handle, p_str(params, "query", "")).await? }),
                    "create" => serde_json::json!({ "bufferId": manage::create(state, &handle, p_str(params, "name", ""), p_bool(params, "private", false)).await? }),
                    "openWith" => {
                        let users: Vec<String> = params.get("users").and_then(|v| v.as_array()).map(|l| l.iter().filter_map(|u| u.as_str().map(str::to_string)).collect()).unwrap_or_default();
                        serde_json::json!({ "bufferId": backend::slack::people::open_with(state, &handle, &users).await? })
                    }
                    "workspace" => backend::slack::events::workspace_facts(&handle),
                    "search" => backend::slack::extra::search(state, &handle, buffer.as_ref(), p_str(params, "query", ""), p_i64(params, "limit", 50) as usize).await?,
                    "searchFiles" => backend::slack::extra::search_files(&handle, p_str(params, "query", "")).await?,
                    "saved" => backend::slack::extra::saved(state, &handle).await?,
                    "setSaved" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("setSaved needs a Slack \"bufferId\""))?;
                        backend::slack::extra::set_saved(&handle, &b, p_str(params, "messageId", ""), p_bool(params, "saved", true)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "bookmarks" => backend::slack::extra::bookmarks(&handle, &buffer.clone().ok_or_else(|| anyhow::anyhow!("bookmarks needs a Slack \"bufferId\""))?).await?,
                    "setBookmark" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("setBookmark needs a Slack \"bufferId\""))?;
                        backend::slack::extra::set_bookmark(&handle, &b, p_str_opt(params, "id"), p_str(params, "title", ""), p_str(params, "link", ""), p_bool(params, "remove", false)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "permalink" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("permalink needs a Slack \"bufferId\""))?;
                        serde_json::json!({ "url": backend::slack::extra::permalink(&handle, &b, p_str(params, "messageId", "")).await? })
                    }
                    "deleteFile" => {
                        backend::slack::extra::delete_file(&handle, p_str(params, "fileId", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "settings" => backend::slack::manage::settings(&handle, &buffer.clone().ok_or_else(|| anyhow::anyhow!("settings needs a Slack \"bufferId\""))?).await?,
                    "change" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("change needs a Slack \"bufferId\""))?;
                        backend::slack::manage::change(state, &handle, &b, p_str(params, "what", ""), p_str(params, "value", "")).await?;
                        backend::slack::manage::settings(&handle, &b).await?
                    }
                    "huddleJoin" => backend::slack::huddles::join(&handle, &buffer.clone().ok_or_else(|| anyhow::anyhow!("huddleJoin needs a Slack \"bufferId\""))?).await?,
                    "huddleLeave" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("huddleLeave needs a Slack \"bufferId\""))?;
                        backend::slack::huddles::leave(&handle, &b, p_str(params, "roomId", ""), p_str(params, "attendeeId", "")).await;
                        serde_json::json!({ "ok": true })
                    }
                    "huddleCaptions" => {
                        backend::slack::huddles::captions(&handle, p_str(params, "roomId", ""), p_bool(params, "on", false)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "emoji" => serde_json::json!({ "shown": backend::slack::emoji::shown(&handle, p_str(params, "name", "")) }),
                    "invites" => serde_json::json!({ "invites": backend::slack::shared::refresh(state, &handle).await? }),
                    "answerInvite" => {
                        backend::slack::shared::answer(state, &handle, p_str(params, "id", ""), p_bool(params, "accept", false)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "share" => backend::slack::shared::share(&handle, &buffer.clone().ok_or_else(|| anyhow::anyhow!("share needs a Slack \"bufferId\""))?).await?,
                    "shareDm" => backend::slack::shared::share_dm(&handle).await?,
                    "inviteNew" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("inviteNew needs a Slack \"bufferId\""))?;
                        backend::slack::manage::invite_new(&handle, &b, p_str(params, "email", ""), p_str(params, "as", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "unshare" => {
                        backend::slack::shared::unshare(&handle, p_str(params, "id", ""), p_bool(params, "direct", false)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "threads" => backend::slack::extra::threads(state, &handle).await?,
                    "draft" => serde_json::json!({ "text": buffer.as_ref().map(|b| backend::slack::drafts::read(&handle, b, p_str(params, "rootId", ""))).unwrap_or_default() }),
                    "saveDraft" => {
                        let b = buffer.clone().ok_or_else(|| anyhow::anyhow!("saveDraft needs a Slack \"bufferId\""))?;
                        backend::slack::drafts::save(&handle, &b, p_str(params, "rootId", ""), p_str(params, "text", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "scheduled" => backend::slack::later::scheduled(state, &handle).await?,
                    "schedule" => backend::slack::later::schedule(&handle, &buffer.clone().ok_or_else(|| anyhow::anyhow!("schedule needs a Slack \"bufferId\""))?, p_str(params, "text", ""), p_i64(params, "at", 0), p_str_opt(params, "threadId")).await?,
                    "unschedule" => {
                        backend::slack::later::unschedule(&handle, p_str(params, "id", ""), p_str(params, "version", "")).await?;
                        backend::slack::later::scheduled(state, &handle).await?
                    }
                    "reminders" => backend::slack::later::reminders(&handle).await?,
                    "remind" => backend::slack::later::remind(&handle, p_str(params, "text", ""), p_str(params, "when", "")).await?,
                    "finishReminder" => {
                        backend::slack::later::finish_reminder(&handle, p_str(params, "id", ""), p_bool(params, "delete", false)).await?;
                        backend::slack::later::reminders(&handle).await?
                    }
                    "canvas" => backend::slack::later::canvas(&handle, buffer.as_ref(), p_str_opt(params, "fileId")).await?,
                    "groups" => backend::slack::manage::groups(&handle).await?,
                    "changeGroup" => {
                        backend::slack::manage::change_group(&handle, p_str(params, "do", ""), p_str(params, "groupId", ""), params).await?;
                        backend::slack::manage::groups(&handle).await?
                    }
                    "autocomplete" => backend::slack::manage::complete(&handle, p_str(params, "query", ""), p_bool(params, "channels", false)),
                    "profile" => backend::slack::own::profile(&handle).await?,
                    "setProfile" => {
                        backend::slack::own::set_profile(state, &handle, params).await?;
                        backend::slack::own::profile(&handle).await?
                    }
                    "setPhoto" => {
                        backend::slack::own::set_photo(&handle, p_str_opt(params, "path")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "snooze" => {
                        backend::slack::own::snooze(state, &handle, p_i64(params, "minutes", 60)).await?;
                        backend::slack::own::profile(&handle).await?
                    }
                    "endDnd" => {
                        backend::slack::own::end_dnd(state, &handle, p_bool(params, "schedule", false)).await?;
                        backend::slack::own::profile(&handle).await?
                    }
                    "openDm" => serde_json::json!({ "bufferId": backend::slack::people::open_dm(state, &handle, p_str(params, "user", "")).await? }),
                    other => anyhow::bail!("there is no Slack action called {other}"),
                })
            }
            .await;
            match answer {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Mattermost's own verbs (backend/mattermost): one call, with what to do.
        "mattermost" => {
            let action = p_str(params, "action", "");
            let buffer = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("mattermost:"));
            let account = buffer.as_ref().map(|b| b.account_id.clone()).or_else(|| p_str_opt(params, "accountId").map(str::to_string)).unwrap_or_default();
            let Some(handle) = state.runtime.mattermost_handle(&account).filter(|_| account.starts_with("mattermost:")) else {
                return (None, Some("that Mattermost account is not connected".to_string()));
            };
            let team = p_str(params, "teamId", "").to_string();
            let need_buffer = || buffer.clone().ok_or_else(|| anyhow::anyhow!("{action} needs a Mattermost \"bufferId\""));
            let answer: anyhow::Result<serde_json::Value> = async {
                use backend::mattermost::{extra, manage, people};
                Ok(match action {
                    "search" => extra::search(state, &handle, buffer.as_ref(), p_str(params, "query", ""), p_i64(params, "limit", 50) as usize).await?,
                    "searchFiles" => extra::search_files(&handle, &team, p_str(params, "query", "")).await?,
                    "saved" => extra::saved(state, &handle).await?,
                    "setSaved" => {
                        extra::set_saved(&handle, p_str(params, "messageId", ""), p_bool(params, "saved", true)).await?;
                        extra::saved_changed(state, &handle);
                        serde_json::json!({ "ok": true })
                    }
                    "threads" => extra::threads(state, &handle, &team, p_bool(params, "unread", false)).await?,
                    "followThread" => {
                        extra::follow(&handle, &team, p_str(params, "threadId", ""), p_bool(params, "follow", true)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "readThread" => {
                        extra::read_thread(&handle, &team, p_str(params, "threadId", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "drafts" => extra::drafts(state, &handle, &team).await?,
                    "saveDraft" => {
                        extra::save_draft(&handle, &need_buffer()?, p_str_opt(params, "rootId"), p_str(params, "text", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "scheduled" => extra::scheduled(state, &handle, &team).await?,
                    "schedule" => extra::schedule(&handle, &need_buffer()?, p_str(params, "text", ""), p_str_opt(params, "rootId"), p_i64(params, "at", 0)).await?,
                    "unschedule" => {
                        extra::unschedule(&handle, p_str(params, "id", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "bookmarks" => extra::bookmarks(&handle, &need_buffer()?).await?,
                    "setBookmark" => {
                        extra::set_bookmark(&handle, &need_buffer()?, p_str_opt(params, "id"), p_str(params, "name", ""), p_str(params, "url", ""), p_bool(params, "remove", false)).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "acknowledge" => {
                        backend::mattermost::send::acknowledge(state, &need_buffer()?, p_str(params, "messageId", ""), p_bool(params, "ack", true)).await.map_err(|e| anyhow::anyhow!(e))?;
                        serde_json::json!({ "ok": true })
                    }
                    "powers" => manage::powers(&handle, &need_buffer()?),
                    "manage" => manage::run(state, &handle, &need_buffer()?, p_str(params, "do", ""), params).await?,
                    "openTeams" => manage::open_teams(&handle).await?,
                    "browse" => manage::browse(&handle, &team, p_str(params, "term", "")).await?,
                    "joinChannel" => serde_json::json!({ "bufferId": manage::join_listed(state, &handle, p_str(params, "channelId", "")).await? }),
                    "createChannel" => serde_json::json!({ "bufferId": manage::create_channel(state, &handle, &team, p_str(params, "name", ""), p_bool(params, "private", false), p_str(params, "purpose", "")).await? }),
                    "leaveTeam" => {
                        manage::leave_team(state, &handle, &team).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "openGroup" => {
                        let people: Vec<String> = params.get("people").and_then(|v| v.as_array()).map(|l| l.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default();
                        serde_json::json!({ "bufferId": people::open_group(state, &handle, &people).await? })
                    }
                    "ownProfile" => people::own_profile(&handle).await?,
                    "setProfile" => {
                        people::set_profile(&handle, params).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "setAvatar" => {
                        people::set_avatar(&handle, p_str(params, "path", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "setCustomStatus" => {
                        let text = p_str(params, "text", "");
                        if text.trim().is_empty() && p_str(params, "emoji", "").is_empty() {
                            people::apply_status(&handle, "", Some("")).await?;
                        } else {
                            people::set_custom_status(&handle, p_str(params, "emoji", ""), text, p_str_opt(params, "until")).await?;
                        }
                        serde_json::json!({ "ok": true })
                    }
                    "sessions" => people::sessions(&handle).await?,
                    "revokeSession" => {
                        people::revoke_session(&handle, p_str(params, "sessionId", "")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "autocomplete" => {
                        let channel = buffer.as_ref().and_then(|b| b.remote_id.clone()).unwrap_or_default();
                        people::autocomplete(&handle, &channel, &team, p_str(params, "query", "")).await?
                    }
                    "server" => backend::mattermost::events::server_facts(&handle),
                    "setCollapsedThreads" => {
                        let own = handle.own_id();
                        let on = p_bool(params, "on", true);
                        handle.api.put(&format!("/api/v4/users/{own}/preferences"), &serde_json::json!([{ "user_id": own, "category": "display_settings", "name": "collapsed_reply_threads", "value": if on { "on" } else { "off" } }])).await.map_err(|e| anyhow::anyhow!("{e}"))?;
                        handle.world.lock().unwrap_or_else(|e| e.into_inner()).collapsed_choice = Some(on);
                        backend::mattermost::events::register_all(state, &handle);
                        serde_json::json!({ "ok": true })
                    }
                    // A call (backend/mattermost/calls.rs): the window's peer connection says what it has to say through
                    // these, and hears the server's side as `mattermostCallSignal`.
                    "callJoin" => backend::mattermost::calls::join(state, &handle, &need_buffer()?).await?,
                    "callDecline" => {
                        backend::mattermost::calls::decline(state, &handle, &need_buffer()?).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "callHost" => {
                        backend::mattermost::calls::host(&handle, &need_buffer()?, p_str(params, "do", ""), p_str_opt(params, "sessionId")).await?;
                        serde_json::json!({ "ok": true })
                    }
                    "callSdp" | "callIce" | "callMute" | "callScreen" | "callHand" | "callReact" | "callLeave" => {
                        use backend::mattermost::calls::Say;
                        let buffer = need_buffer()?;
                        let said = match action {
                            "callSdp" => Say::Sdp(p_str(params, "sdp", "").to_string()),
                            "callIce" => Say::Ice(p_str(params, "candidate", "").to_string()),
                            "callMute" => Say::Action(if p_bool(params, "muted", true) { "mute" } else { "unmute" }, serde_json::json!({})),
                            "callScreen" if p_bool(params, "on", true) => Say::Action("screen_on", serde_json::json!({ "data": serde_json::json!({ "screenStreamID": p_str(params, "streamId", "") }).to_string() })),
                            "callScreen" => Say::Action("screen_off", serde_json::json!({})),
                            "callHand" => Say::Action(if p_bool(params, "raised", true) { "raise_hand" } else { "unraise_hand" }, serde_json::json!({})),
                            "callReact" => {
                                let name = backend::mattermost::emoji::wire_name(p_str(params, "emoji", ""));
                                let unicode = backend::mattermost::emoji::char_of(&name).map(|c| c.chars().map(|ch| format!("{:x}", ch as u32)).collect::<Vec<_>>().join("-")).unwrap_or_default();
                                Say::Action("react", serde_json::json!({ "data": serde_json::json!({ "name": name, "unified": unicode, "literal": "" }).to_string() }))
                            }
                            _ => Say::Leave,
                        };
                        backend::mattermost::calls::say(&buffer.id, said)?;
                        serde_json::json!({ "ok": true })
                    }
                    other => anyhow::bail!("there is no Mattermost action called {other}"),
                })
            }
            .await;
            match answer {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // An XMPP account is its JID and password on a server of its own: no sign-in flow to wait on, so the account is
        // made, kept and connected at once, and how the connection fares is the usual connection state. A server with its
        // own certificate authority, or a self-signed certificate the person has looked at and pinned, is named here too.
        "addXmppAccount" => {
            // A password, a client certificate (SASL EXTERNAL), or neither for an anonymous session.
            let anonymous = p_bool(params, "anonymous", false);
            let client_cert_pem = p_str(params, "clientCertPem", "").trim().to_string();
            let password = p_str(params, "password", "");
            let Some(jid) = p_str_opt(params, "jid") else {
                return (None, Some("addXmppAccount requires \"jid\"".to_string()));
            };
            if password.is_empty() && client_cert_pem.is_empty() && !anonymous {
                return (None, Some("addXmppAccount requires \"password\" (or a client certificate, or an anonymous sign-in)".to_string()));
            }
            let jid = if anonymous {
                // The server's address alone; a user part typed with it is not one's own (the server will choose).
                match tokio_xmpp::jid::Jid::new(jid.trim().trim_start_matches('@')) {
                    Ok(j) => j.domain().as_str().trim_end_matches('.').to_string(),
                    Err(e) => return (None, Some(format!("{jid:?} is not a server's address: {e}"))),
                }
            } else {
                match backend::xmpp::connect::normalise_jid(jid) {
                    Ok(jid) => jid.to_string(),
                    Err(e) => return (None, Some(e)),
                }
            };
            let security = match p_str(params, "security", "starttls") {
                "direct" => "direct",
                "websocket" => "websocket",
                _ => "starttls",
            };
            let pin = p_str(params, "pinSha256", "");
            if !pin.trim().is_empty() && backend::xmpp::transport::normalise_pin(pin).is_none() {
                return (None, Some("the pinned certificate must be a SHA-256 fingerprint (64 hex digits)".to_string()));
            }
            let existing_xmpp_id = format!("xmpp:{jid}");
            let existing_routed = state.accounts.is_routed(&existing_xmpp_id) || p_str_opt(params, "accountId").is_some_and(|id| state.accounts.is_routed(id));
            let config = crate::accounts::XmppAccountConfig {
                jid,
                password: password.to_string(),
                host: p_str(params, "host", "").trim().to_string(),
                port: params.get("port").and_then(|v| v.as_u64()).and_then(|v| u16::try_from(v).ok()).unwrap_or(0),
                security: security.to_string(),
                ca_pem: p_str(params, "caPem", "").to_string(),
                pin_sha256: backend::xmpp::transport::normalise_pin(pin).unwrap_or_default(),
                resource: p_str(params, "resource", "").trim().to_string(),
                // The form's Tor switch (or existing account's route, never lowered).
                use_tor: p_bool(params, "useTor", false) || existing_routed,
                client_cert_pem: client_cert_pem.clone(),
                anonymous,
                ..Default::default()
            };
            if !config.client_cert_pem.is_empty() {
                let check = backend::xmpp::transport::Settings { account_id: String::new(), host: String::new(), port: 0, direct: false, websocket: false, ca_pem: String::new(), pin_sha256: String::new(), client_cert_pem: config.client_cert_pem.clone() };
                if let Err(e) = backend::xmpp::transport::tls_config(&check, &Default::default()) {
                    return (None, Some(format!("{e:#}")));
                }
            }
            if !config.resource.is_empty() && tokio_xmpp::jid::BareJid::new(&config.jid).ok().and_then(|b| b.with_resource_str(&config.resource).ok()).is_none() {
                return (None, Some(format!("{:?} cannot be a resource", config.resource)));
            }
            match state.accounts.add_xmpp(config) {
                Ok(config) => {
                    let account_id = config.account_id();
                    backend::xmpp::spawn(state.clone(), config);
                    (Some(serde_json::json!({ "accountId": account_id })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Rooms: joining one (and keeping it among the account's bookmarks), what the account's own server offers, who
        // is invited, and what a room's owner and moderators do. A room is the buffer's `remoteId`.
        "xmppJoinRoom" | "xmppListRooms" | "xmppInvites" | "xmppAnswerInvite" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            match method {
                "xmppInvites" => (Some(serde_json::json!(backend::xmpp::messages::invites_json(&handle))), None),
                "xmppListRooms" => {
                    // The conference services of the account's own server, found by asking it what it hosts.
                    let domain = handle.own().domain().as_str().to_string();
                    let Ok(server) = domain.parse::<tokio_xmpp::jid::Jid>() else { return (None, Some("the server's address is not usable".to_string())) };
                    let items = match handle.request(Some(server), false, tokio_xmpp::minidom::Element::builder("query", backend::xmpp::ns::DISCO_ITEMS).build()).await {
                        Ok(q) => q.map(|q| q.children().filter_map(|c| c.attr("jid").map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default(),
                        Err(e) => return (None, Some(e.words())),
                    };
                    let mut rooms = Vec::new();
                    for service in items {
                        let Ok(jid) = service.parse::<tokio_xmpp::jid::Jid>() else { continue };
                        let info = handle.request(Some(jid.clone()), false, tokio_xmpp::minidom::Element::builder("query", backend::xmpp::ns::DISCO_INFO).build()).await.ok().flatten();
                        if !info.is_some_and(|q| q.children().any(|c| c.name() == "identity" && c.attr("category") == Some("conference"))) {
                            continue;
                        }
                        if let Ok(list) = backend::xmpp::muc::list_rooms(&handle, &jid).await {
                            rooms.extend(list.into_iter().map(|(jid, name)| serde_json::json!({ "jid": jid, "name": name, "service": service })));
                        }
                    }
                    (Some(serde_json::json!({ "rooms": rooms })), None)
                }
                "xmppAnswerInvite" => {
                    let Some(room) = p_str_opt(params, "roomId") else { return (None, Some("xmppAnswerInvite requires \"roomId\"".to_string())) };
                    let invite = {
                        let mut s = handle.session();
                        let at = s.room_invites.iter().position(|i| i.room == room);
                        at.map(|at| s.room_invites.remove(at))
                    };
                    backend::xmpp::messages::announce_invites(state, &handle);
                    let (Some(invite), Ok(jid)) = (invite, room.parse::<tokio_xmpp::jid::BareJid>()) else { return (None, Some("no such invitation".to_string())) };
                    if p_bool(params, "accept", true) {
                        if let Err(e) = backend::xmpp::muc::join(state, &handle, &jid, None, invite.password.as_deref()).await {
                            return (None, Some(e));
                        }
                        let before = backend::xmpp::bookmarks::fetch(&handle, room).await.unwrap_or_default();
                        let _ = backend::xmpp::bookmarks::save(&handle, &backend::xmpp::bookmarks::Bookmark { room: room.to_string(), autojoin: true, password: invite.password.or(before.password), name: before.name, nick: before.nick, extensions: before.extensions }).await;
                    }
                    (Some(ok_node()), None)
                }
                _ => {
                    let jid = match p_str_opt(params, "jid").map(backend::xmpp::connect::normalise_jid) {
                        Some(Ok(jid)) => jid,
                        Some(Err(e)) => return (None, Some(e)),
                        None => return (None, Some("xmppJoinRoom requires \"jid\"".to_string())),
                    };
                    let nick = p_str_opt(params, "nick").map(str::trim).filter(|n| !n.is_empty());
                    let password = p_str_opt(params, "password").filter(|p| !p.is_empty());
                    if let Err(e) = backend::xmpp::muc::join(state, &handle, &jid, nick, password).await {
                        return (None, Some(e));
                    }
                    let nick_used = handle.session().rooms.get(&jid).map(|r| r.nick.clone());
                    if p_bool(params, "bookmark", true) {
                        // What is already bookmarked for the room (its name, what other clients keep with it) is kept.
                        let before = backend::xmpp::bookmarks::fetch(&handle, jid.as_str()).await.unwrap_or_default();
                        let b = backend::xmpp::bookmarks::Bookmark { room: jid.to_string(), autojoin: true, nick: nick_used.or(before.nick), password: password.map(str::to_string).or(before.password), name: before.name, extensions: before.extensions };
                        if let Err(e) = backend::xmpp::bookmarks::save(&handle, &b).await {
                            tracing::info!("xmpp: the room was joined but not bookmarked: {e}");
                        }
                    }
                    let buffer = backend::xmpp::muc::find_buffer(state, &handle, &jid);
                    (Some(serde_json::json!({ "bufferId": buffer.map(|b| b.id) })), None)
                }
            }
        }

        // What this account may do in a room, from its own role and standing there: advisory, since the room decides.
        "getXmppPowers" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("xmpp:") && b.kind == "channel") else {
                return (Some(serde_json::json!({})), None);
            };
            let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) else { return (Some(serde_json::json!({})), None) };
            let room = buffer.remote_id.as_deref().and_then(|r| r.parse::<tokio_xmpp::jid::BareJid>().ok());
            let (role, affiliation) = room.and_then(|r| handle.session().rooms.get(&r).map(|room| (room.own_role.clone(), room.own_affiliation.clone()))).unwrap_or_default();
            let moderator = role == "moderator";
            let admin = matches!(affiliation.as_str(), "admin" | "owner");
            (Some(serde_json::json!({ "canKick": moderator, "canMute": moderator, "canOp": moderator, "canBan": admin })), None)
        }

        "xmppRoomAction" | "xmppRoomConfig" | "xmppSetRoomConfig" | "xmppInvite" | "xmppSetSubject" | "xmppSetNick" | "xmppAffiliations" | "xmppDestroyRoom" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("xmpp:") && b.kind == "channel") else {
                return (None, Some(format!("{method} needs a room's \"bufferId\"")));
            };
            let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let Some(room) = buffer.remote_id.as_deref().and_then(|r| r.parse::<tokio_xmpp::jid::BareJid>().ok()) else { return (None, Some("this is not a room".to_string())) };
            let reason = p_str(params, "reason", "");
            let result: Result<serde_json::Value, String> = match method {
                "xmppSetSubject" => {
                    backend::xmpp::muc_admin::set_subject(&handle, &room, p_str(params, "subject", "")).await;
                    Ok(serde_json::json!({}))
                }
                "xmppSetNick" => backend::xmpp::muc_admin::change_nick(&handle, &room, p_str(params, "nick", "")).await.map(|_| serde_json::json!({})),
                "xmppInvite" => match p_str_opt(params, "jid").map(backend::xmpp::connect::normalise_jid) {
                    Some(Ok(who)) => {
                        backend::xmpp::muc_admin::invite(&handle, &room, &who, reason, None).await;
                        Ok(serde_json::json!({}))
                    }
                    Some(Err(e)) => Err(e),
                    None => Err("xmppInvite requires \"jid\"".to_string()),
                },
                "xmppAffiliations" => backend::xmpp::muc_admin::affiliates(&handle, &room, p_str(params, "affiliation", "member")).await.map(|l| serde_json::json!({ "people": l.into_iter().map(|(jid, reason)| serde_json::json!({ "jid": jid, "reason": reason })).collect::<Vec<_>>() })),
                "xmppRoomConfig" => backend::xmpp::muc_admin::config(&handle, &room).await.map(|f| serde_json::json!(f)),
                "xmppSetRoomConfig" => match backend::xmpp::muc_admin::config(&handle, &room).await {
                    Ok(form) => backend::xmpp::muc_admin::set_config(&handle, &room, &form, params.get("answers").unwrap_or(&serde_json::Value::Null)).await.map(|_| serde_json::json!({})),
                    Err(e) => Err(e),
                },
                "xmppDestroyRoom" => backend::xmpp::muc_admin::destroy(&handle, &room, reason).await.map(|_| serde_json::json!({})),
                _ => {
                    // A person is removed, silenced, given voice, made a moderator, banned: each is a role or an
                    // affiliation, and which one decides how the person is named (a role by nickname, an affiliation
                    // by address).
                    let action = p_str(params, "action", "");
                    let nick = p_str(params, "nick", "");
                    let jid = p_str_opt(params, "jid").and_then(|j| backend::xmpp::connect::normalise_jid(j).ok());
                    let known = handle.session().rooms.get(&room).and_then(|r| r.occupants.get(nick).and_then(|o| o.jid.clone()));
                    let address = jid.or(known);
                    match (action, address.as_ref()) {
                        ("kick", _) => backend::xmpp::muc_admin::set_role(&handle, &room, nick, "none", reason).await,
                        ("mute", _) => backend::xmpp::muc_admin::set_role(&handle, &room, nick, "visitor", reason).await,
                        ("voice", _) => backend::xmpp::muc_admin::set_role(&handle, &room, nick, "participant", reason).await,
                        ("moderator", _) => backend::xmpp::muc_admin::set_role(&handle, &room, nick, "moderator", reason).await,
                        ("ban", Some(a)) => backend::xmpp::muc_admin::set_affiliation(&handle, &room, a, "outcast", reason).await,
                        ("unban" | "unmember", Some(a)) => backend::xmpp::muc_admin::set_affiliation(&handle, &room, a, "none", reason).await,
                        ("member" | "admin" | "owner", Some(a)) => backend::xmpp::muc_admin::set_affiliation(&handle, &room, a, action, reason).await,
                        (_, None) => Err("this room does not show that person's address, so it cannot be done by address".to_string()),
                        _ => Err(format!("unknown room action {action:?}")),
                    }
                    .map(|_| serde_json::json!({}))
                }
            };
            match result {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The people on an XMPP account's roster, and what can be done with them. A request for somebody's presence is
        // what a contact is, so adding one sends it; the other side answers on its own time, and the answer arrives as a
        // roster push.
        "xmppAddContact" | "xmppRemoveContact" | "xmppSetContact" | "xmppRequests" | "xmppAnswerRequest" | "xmppOpenChat" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            if method == "xmppRequests" {
                return (Some(serde_json::json!({ "requests": backend::xmpp::roster::requests(&handle) })), None);
            }
            let jid = match p_str_opt(params, "jid").map(backend::xmpp::connect::normalise_jid) {
                Some(Ok(jid)) => jid,
                Some(Err(e)) => return (None, Some(e)),
                None => return (None, Some(format!("{method} requires \"jid\""))),
            };
            let name = p_str_opt(params, "name").map(str::trim).filter(|n| !n.is_empty());
            if method == "xmppOpenChat" {
                // A conversation with somebody who is not on the roster: nothing is asked of them, and nothing is told them
                // until something is said.
                let buffer = backend::xmpp::roster::ensure_buffer(state, &handle, &jid);
                return (Some(serde_json::json!({ "bufferId": buffer.id })), None);
            }
            let result = match method {
                "xmppAddContact" => backend::xmpp::roster::add_contact(&handle, &jid, name, p_str_opt(params, "group").map(str::trim).filter(|g| !g.is_empty()), p_str_opt(params, "preauth").map(str::trim)).await,
                "xmppRemoveContact" => backend::xmpp::roster::remove_contact(&handle, &jid).await,
                "xmppSetContact" => {
                    let groups = params.get("groups").and_then(|v| v.as_array()).map(|l| l.iter().filter_map(|g| g.as_str().map(str::to_string)).collect::<Vec<_>>());
                    backend::xmpp::roster::set_item(&handle, &jid, name, groups).await
                }
                _ => {
                    if p_bool(params, "accept", true) {
                        backend::xmpp::roster::accept_request(&handle, &jid).await;
                    } else {
                        backend::xmpp::roster::answer_subscription(&handle, &jid, false).await;
                    }
                    backend::xmpp::roster::announce_requests(state, &handle);
                    Ok(())
                }
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The certificate an XMPP account's server showed and was refused for, for the person to look at. Nothing is
        // trusted by being asked about: `trustXmppCertificate` pins exactly the fingerprint it is given if, and only if,
        // it is the one the server last showed.
        "getXmppCertificate" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some("getXmppCertificate requires \"accountId\"".to_string())) };
            match backend::xmpp::transport::refused_by(account_id) {
                Some(seen) => {
                    // What the certificate says, and - for one that replaced a pinned certificate - what is different.
                    let details = backend::xmpp::transport::cert_details(&seen.der);
                    let pinned: Option<backend::xmpp::transport::CertDetails> = state.accounts.get_xmpp(account_id).filter(|a| !a.pin_sha256.is_empty()).and_then(|a| serde_json::from_str(&a.pin_info).ok());
                    let changed = match (&pinned, &details) {
                        (Some(before), Some(now)) => backend::xmpp::transport::what_changed(before, now),
                        _ => Vec::new(),
                    };
                    (Some(serde_json::json!({ "sha256": seen.sha256, "refused": seen.refused, "details": details, "pinned": pinned, "changed": changed })), None)
                }
                None => (Some(serde_json::json!({})), None),
            }
        }

        // Files sent device to device (XEP-0234): the offers waiting, an answer to one, and one sent directly by choice.
        "xmppFileOffers" | "xmppAnswerFile" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            if method == "xmppFileOffers" {
                return (Some(serde_json::json!(backend::xmpp::filetransfer::offers_json(&handle))), None);
            }
            match backend::xmpp::filetransfer::answer(state, &handle, p_str(params, "sid", ""), p_bool(params, "accept", true)).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        "xmppSendDirect" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("xmpp:") && b.kind == "dm") else { return (None, Some("xmppSendDirect needs a conversation with a person".to_string())) };
            let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let peer = buffer.remote_id.as_deref().and_then(|r| r.parse::<tokio_xmpp::jid::BareJid>().ok());
            match peer {
                Some(peer) if backend::xmpp::filetransfer::device_for(&handle, &peer).await.is_some() => {
                    backend::xmpp::filetransfer::send_later(state, &handle, &buffer, p_str(params, "path", ""));
                    (Some(serde_json::json!({ "started": true })), None)
                }
                _ => (None, Some("No device of theirs that is online takes files sent directly".to_string())),
            }
        }

        // The contact list to a file, and from one (roster XML, a XEP-0227 export, or addresses one a line).
        "xmppExportContacts" | "xmppImportContacts" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let Some(path) = p_str_opt(params, "path").filter(|p| !p.is_empty()) else { return (None, Some(format!("{method} requires \"path\""))) };
            if method == "xmppExportContacts" {
                let text = backend::xmpp::contacts::export(&handle);
                let count = handle.session().roster.len();
                return match std::fs::write(path, text) {
                    Ok(()) => (Some(serde_json::json!({ "exported": count })), None),
                    Err(e) => (None, Some(format!("{path}: {e}"))),
                };
            }
            let text = match std::fs::read_to_string(path) {
                Ok(t) => t,
                Err(e) => return (None, Some(format!("{path}: {e}"))),
            };
            match backend::xmpp::contacts::parse(&text) {
                Ok(entries) => (Some(serde_json::to_value(backend::xmpp::contacts::import(&handle, &entries, p_bool(params, "ask", true)).await).unwrap_or_default()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // What the account publishes (PEP nodes): listed, who may read each changed, emptied, deleted.
        "xmppNodes" | "xmppNodeAccess" | "xmppNodeRemove" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let node = p_str(params, "node", "").to_string();
            let result = match method {
                "xmppNodes" => backend::xmpp::nodes::list(&handle).await.map(|n| serde_json::json!({ "nodes": n })),
                "xmppNodeAccess" => backend::xmpp::nodes::set_access(&handle, &node, p_str(params, "access", "presence")).await.map(|_| serde_json::json!({})),
                _ => backend::xmpp::nodes::remove(&handle, &node, p_bool(params, "delete", false)).await.map(|_| serde_json::json!({})),
            };
            match result {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Privacy lists (XEP-0016): read, written whole, and chosen as default or active.
        "xmppPrivacyLists" | "xmppPrivacyRules" | "xmppSetPrivacyList" | "xmppChoosePrivacyList" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let name = p_str(params, "name", "").to_string();
            let result = match method {
                "xmppPrivacyLists" => backend::xmpp::privacy::lists(&handle).await.map(|l| serde_json::to_value(l).unwrap_or_default()),
                "xmppPrivacyRules" => backend::xmpp::privacy::rules(&handle, &name).await.map(|r| serde_json::json!({ "rules": r.iter().map(|x| serde_json::json!({ "rule": x, "words": backend::xmpp::privacy::words(x) })).collect::<Vec<_>>() })),
                "xmppSetPrivacyList" => match serde_json::from_value::<Vec<backend::xmpp::privacy::Rule>>(params.get("rules").cloned().unwrap_or_default()) {
                    Ok(rules) => backend::xmpp::privacy::set(&handle, &name, &rules).await.map(|_| serde_json::json!({})),
                    Err(e) => Err(format!("the rules are not readable: {e}")),
                },
                _ => backend::xmpp::privacy::choose(&handle, p_str(params, "which", "default"), &name).await.map(|_| serde_json::json!({})),
            };
            match result {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Invitations (XEP-0401): which kinds the account's server makes, and one made.
        "xmppInviteKinds" | "xmppCreateInvite" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            if method == "xmppInviteKinds" {
                return (Some(serde_json::json!({ "kinds": backend::xmpp::invites::offered(&handle).await })), None);
            }
            match backend::xmpp::invites::create(&handle, p_str(params, "kind", "contact")).await {
                Ok(invite) => (Some(serde_json::to_value(invite).unwrap_or_default()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A room's picture (XEP-0486), set by an owner: a file, or "" to take it off.
        "xmppSetRoomAvatar" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)) else { return (None, Some("xmppSetRoomAvatar requires a known \"bufferId\"".to_string())) };
            let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let Some(room) = buffer.remote_id.as_deref().and_then(|r| r.parse::<tokio_xmpp::jid::BareJid>().ok()).filter(|_| buffer.kind == "channel") else { return (None, Some("that is not a room".to_string())) };
            match backend::xmpp::avatars::set_room(&handle, &room, p_str(params, "path", "")).await {
                Ok(()) => {
                    // Shown at once rather than when the room says (some do not say).
                    backend::xmpp::muc::refresh_avatar(state, &handle, &room).await;
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(e)),
            }
        }

        // The account's own profile (its vCard and nickname), as it can be edited, and the edit.
        "xmppGetProfile" | "xmppSetProfile" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            if method == "xmppGetProfile" {
                return (Some(backend::xmpp::pep::own(&handle).await), None);
            }
            let own = backend::xmpp::pep::Own {
                full_name: p_str(params, "fullName", "").to_string(),
                nickname: p_str(params, "nickname", "").to_string(),
                email: p_str(params, "email", "").to_string(),
                url: p_str(params, "url", "").to_string(),
                note: p_str(params, "note", "").to_string(),
            };
            match backend::xmpp::pep::set_own(&handle, &own).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // An account's connection settings, as the card's Connection tab shows them, and how it last signed in.
        "getXmppSettings" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some("getXmppSettings requires \"accountId\"".to_string())) };
            let Some(a) = state.accounts.get_xmpp(account_id) else { return (None, Some("no such account".to_string())) };
            let pinned: Option<backend::xmpp::transport::CertDetails> = serde_json::from_str(&a.pin_info).ok();
            (
                Some(serde_json::json!({
                    "jid": a.jid, "host": a.host, "port": a.port, "security": if a.security.is_empty() { "starttls" } else { a.security.as_str() },
                    "caPem": a.ca_pem, "pinSha256": a.pin_sha256, "clientCertPem": a.client_cert_pem, "anonymous": a.anonymous, "pinned": pinned, "resource": a.resource,
                    "lastConnected": a.last_connected, "lastMechanism": a.last_mechanism, "fastToken": !a.fast_token.is_empty(), "fastExpiry": a.fast_expiry,
                    "scramOnly": a.sasl_floor == "scram",
                })),
                None,
            )
        }

        // Changes how an account reaches its server, in place: the server and port, the security, the trusted authority, the
        // pinned certificate, the resource. Checked before it is kept; the account connects again with it.
        "editXmppAccount" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some("editXmppAccount requires \"accountId\"".to_string())) };
            let Some(current) = state.accounts.get_xmpp(account_id) else { return (None, Some("no such account".to_string())) };
            let host = p_str(params, "host", &current.host).trim().to_string();
            let port = match params.get("port") {
                Some(v) => match v.as_u64().and_then(|v| u16::try_from(v).ok()) {
                    Some(p) => p,
                    None => return (None, Some("the port must be a number from 0 to 65535".to_string())),
                },
                None => current.port,
            };
            let security = match p_str(params, "security", &current.security) {
                "direct" => "direct",
                "websocket" => "websocket",
                _ => "starttls",
            }
            .to_string();
            if security == "websocket" && !host.is_empty() && !host.starts_with("wss://") {
                return (None, Some("over a WebSocket the server is a wss:// address, or empty to look it up".to_string()));
            }
            let ca_pem = p_str(params, "caPem", &current.ca_pem).trim().to_string();
            let pin_raw = p_str(params, "pinSha256", &current.pin_sha256).to_string();
            let pin = if pin_raw.trim().is_empty() {
                String::new()
            } else {
                match backend::xmpp::transport::normalise_pin(&pin_raw) {
                    Some(p) => p,
                    None => return (None, Some("the pinned certificate must be a SHA-256 fingerprint (64 hex digits)".to_string())),
                }
            };
            let resource = p_str(params, "resource", &current.resource).trim().to_string();
            if !resource.is_empty() && tokio_xmpp::jid::BareJid::new(&current.jid).ok().and_then(|b| b.with_resource_str(&resource).ok()).is_none() {
                return (None, Some(format!("{resource:?} cannot be a resource")));
            }
            // The trust settings are tried before they are kept: a CA that is not a certificate is said now, not at connecting.
            let client_cert_pem = p_str(params, "clientCertPem", &current.client_cert_pem).trim().to_string();
            let settings = backend::xmpp::transport::Settings { account_id: account_id.to_string(), host: host.clone(), port, direct: security == "direct", websocket: security == "websocket", ca_pem: ca_pem.clone(), pin_sha256: pin.clone(), client_cert_pem: client_cert_pem.clone() };
            if let Err(e) = backend::xmpp::transport::tls_config(&settings, &Default::default()) {
                return (None, Some(format!("{e:#}")));
            }
            let changed = (host != current.host) || port != current.port || security != current.security || ca_pem != current.ca_pem || pin != current.pin_sha256 || resource != current.resource || client_cert_pem != current.client_cert_pem;
            let pin_changed = pin != current.pin_sha256;
            match state.accounts.mutate_xmpp(account_id, move |a| {
                (a.host, a.port, a.security, a.ca_pem, a.resource, a.client_cert_pem) = (host, port, security, ca_pem, resource, client_cert_pem);
                if pin_changed {
                    a.pin_sha256 = pin;
                    a.pin_info.clear();
                }
            }) {
                Ok(true) => {
                    if changed {
                        backend::xmpp::transport::forget_refused(account_id);
                        if let Some(config) = state.accounts.get_xmpp(account_id) {
                            backend::xmpp::spawn(state.clone(), config);
                        }
                    }
                    (Some(serde_json::json!({ "changed": changed })), None)
                }
                Ok(false) => (None, Some("no such account".to_string())),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "trustXmppCertificate" => {
            let (Some(account_id), Some(fingerprint)) = (p_str_opt(params, "accountId"), p_str_opt(params, "sha256")) else {
                return (None, Some("trustXmppCertificate requires \"accountId\" and \"sha256\"".to_string()));
            };
            let Some(seen) = backend::xmpp::transport::refused_by(account_id) else {
                return (None, Some("the server has not shown a certificate that was refused".to_string()));
            };
            if backend::xmpp::transport::normalise_pin(fingerprint).as_deref() != Some(seen.sha256.as_str()) {
                return (None, Some("that is not the certificate the server showed last; connect again and look at it".to_string()));
            }
            let pinned = seen.sha256.clone();
            let info = backend::xmpp::transport::cert_details(&seen.der).and_then(|d| serde_json::to_string(&d).ok()).unwrap_or_default();
            match state.accounts.mutate_xmpp(account_id, move |a| {
                a.pin_sha256 = pinned;
                a.pin_info = info;
            }) {
                Ok(true) => {
                    backend::xmpp::transport::forget_refused(account_id);
                    if let Some(config) = state.accounts.get_xmpp(account_id) {
                        backend::xmpp::spawn(state.clone(), config);
                    }
                    (Some(ok_node()), None)
                }
                Ok(false) => (None, Some("no such account".to_string())),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Making an account on a server: what it asks for, then the answers. A captcha is refused in words. Made, it is signed in as.
        "xmppRegistrationForm" | "xmppRegister" => {
            let address = p_str(params, "jid", "").trim().to_string();
            let domain = address.rsplit('@').next().unwrap_or("").to_string();
            if domain.is_empty() {
                return (None, Some("the server's address is needed".to_string()));
            }
            let route = match capture_sign_in_route(state, "xmpp-registration", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let settings = backend::xmpp::transport::Settings {
                account_id: route.key().to_string(),
                host: p_str(params, "host", "").trim().to_string(),
                port: params.get("port").and_then(|v| v.as_u64()).and_then(|v| u16::try_from(v).ok()).unwrap_or(0),
                direct: p_str(params, "security", "starttls") == "direct",
                websocket: p_str(params, "security", "starttls") == "websocket",
                ca_pem: p_str(params, "caPem", "").to_string(),
                pin_sha256: backend::xmpp::transport::normalise_pin(p_str(params, "pinSha256", "")).unwrap_or_default(),
                client_cert_pem: String::new(),
            };
            let preauth = p_str(params, "preauth", "").to_string();
            let registration = match backend::xmpp::register::form(settings.clone(), &domain, &preauth).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            if method == "xmppRegistrationForm" {
                return (Some(serde_json::json!(registration)), None);
            }
            let Some(form) = registration.form else { return (None, Some("this server asks for its own page to be used".to_string())) };
            let answers = params.get("answers").cloned().unwrap_or(serde_json::Value::Null);
            if let Err(e) = backend::xmpp::register::submit(settings.clone(), &domain, &form, &answers, &preauth).await {
                return (None, Some(e));
            }
            let (Some(user), Some(password)) = (answers.get("username").and_then(|v| v.as_str()), answers.get("password").and_then(|v| v.as_str())) else {
                return (Some(serde_json::json!({ "registered": true })), None);
            };
            let Ok(jid) = backend::xmpp::connect::normalise_jid(&format!("{user}@{domain}")) else { return (Some(serde_json::json!({ "registered": true })), None) };
            let config = crate::accounts::XmppAccountConfig {
                jid: jid.to_string(),
                password: password.to_string(),
                host: settings.host,
                port: settings.port,
                security: if settings.websocket { "websocket".into() } else if settings.direct { "direct".into() } else { "starttls".into() },
                ca_pem: settings.ca_pem,
                pin_sha256: settings.pin_sha256,
                use_tor: route.use_tor(),
                ..Default::default()
            };
            match state.accounts.add_xmpp(config) {
                Ok(config) => {
                    let account_id = config.account_id();
                    backend::xmpp::spawn(state.clone(), config);
                    // An invitation that named who sent it (`xmpp:them?roster;preauth=…`): the new account asks them, with the
                    // same token, as soon as it is in - which is what links the two on a server that does not do it itself.
                    let inviter = p_str(params, "inviter", "").trim().to_string();
                    let preauth = p_str(params, "preauth", "").trim().to_string();
                    if let (Ok(inviter), false) = (backend::xmpp::connect::normalise_jid(&inviter), preauth.is_empty()) {
                        let (state, id) = (state.clone(), account_id.clone());
                        tokio::spawn(async move {
                            for _ in 0..120 {
                                if let Some(handle) = state.runtime.xmpp_handle(&id) {
                                    if let Err(e) = backend::xmpp::roster::add_contact(&handle, &inviter, None, None, Some(&preauth)).await {
                                        tracing::info!("xmpp[{id}]: adding whoever sent the invitation: {e}");
                                    }
                                    return;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            }
                        });
                    }
                    (Some(serde_json::json!({ "registered": true, "accountId": account_id })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Things an XMPP account does on the server it is on: its password, its end, what the server says it is, the people it
        // has blocked, and the commands that things offer (a server's own administration, a gateway's menu).
        "xmppChangePassword" | "xmppDeleteAccount" | "xmppServerInfo" | "xmppBlocklist" | "xmppBlock" | "xmppCommands" | "xmppCommand" | "xmppArchivePrefs" | "xmppSetArchivePrefs" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some(format!("{method} requires \"accountId\""))) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let result: Result<serde_json::Value, String> = match method {
                "xmppChangePassword" => {
                    let new = p_str(params, "password", "").to_string();
                    match backend::xmpp::account::change_password(&handle, &new).await {
                        Ok(()) => {
                            // Kept, so the next connection signs in with it.
                            let kept = new.clone();
                            let _ = state.accounts.mutate_xmpp(account_id, move |a| a.password = kept);
                            Ok(serde_json::json!({}))
                        }
                        Err(e) => Err(e),
                    }
                }
                "xmppDeleteAccount" => backend::xmpp::account::delete(&handle).await.map(|_| serde_json::json!({})),
                "xmppServerInfo" => backend::xmpp::account::server_info(&handle).await,
                "xmppBlocklist" => Ok(serde_json::json!({ "blocked": handle.session().blocked.iter().cloned().collect::<Vec<_>>() })),
                "xmppBlock" => match p_str_opt(params, "jid") {
                    Some(j) => {
                        // Said to the server as spam or abuse too, if the person chose to (XEP-0377).
                        let report = p_str_opt(params, "report").filter(|r| !r.is_empty()).map(|r| (r, p_str(params, "reportText", "")));
                        backend::xmpp::blocking::set_reporting(&handle, j.trim(), p_bool(params, "block", true), report).await.map(|_| serde_json::json!({}))
                    }
                    None => Err("xmppBlock requires \"jid\"".to_string()),
                },
                "xmppArchivePrefs" => backend::xmpp::archive_prefs::get(&handle).await.map(|p| serde_json::json!(p)),
                "xmppSetArchivePrefs" => {
                    let list = |k: &str| params.get(k).and_then(|v| v.as_array()).map(|l| l.iter().filter_map(|j| j.as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default();
                    let prefs = backend::xmpp::archive_prefs::Prefs { default: p_str(params, "default", "always").to_string(), always: list("always"), never: list("never") };
                    backend::xmpp::archive_prefs::set(&handle, &prefs).await.map(|_| serde_json::json!({}))
                }
                _ => {
                    // The address whose commands these are: the account's server by default.
                    let to = p_str_opt(params, "to").filter(|t| !t.is_empty()).map(str::to_string).unwrap_or_else(|| handle.own().domain().as_str().to_string());
                    match to.parse::<tokio_xmpp::jid::Jid>() {
                        Err(_) => Err(format!("{to:?} is not an address")),
                        Ok(to) if method == "xmppCommands" => backend::xmpp::adhoc::list(&handle, &to).await.map(|c| serde_json::json!({ "commands": c })),
                        Ok(to) => {
                            let node = p_str(params, "node", "");
                            let session = p_str(params, "sessionId", "");
                            let action = p_str(params, "action", "execute");
                            let form: Option<backend::xmpp::dataform::Form> = params.get("form").and_then(|f| serde_json::from_value(f.clone()).ok());
                            backend::xmpp::adhoc::run(&handle, &to, node, session, action, form.as_ref(), params.get("answers").unwrap_or(&serde_json::Value::Null)).await.map(|s| serde_json::json!(s))
                        }
                    }
                }
            };
            match result {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            }
        }

        // OMEMO: a conversation encrypted or not, and who is trusted. A fingerprint is the identity key a device showed; trusting
        // one is the person's call after comparing it with the other person.
        "xmppSetEncryption" | "xmppOmemoDevices" | "xmppOmemoTrust" | "xmppOmemoReset" | "xmppOmemoVerifyUri" => {
            let (account_id, buffer) = match method {
                "xmppSetEncryption" => {
                    let Some(b) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("xmpp:") && (b.kind == "dm" || b.kind == "channel")) else {
                        return (None, Some("encryption is turned on for a conversation with a person, or a room".to_string()));
                    };
                    (b.account_id.clone(), Some(b))
                }
                _ => match p_str_opt(params, "accountId") {
                    Some(a) => (a.to_string(), None),
                    None => return (None, Some(format!("{method} requires \"accountId\""))),
                },
            };
            let Some(handle) = state.runtime.xmpp_handle(&account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            let Some(omemo) = handle.session().omemo.clone() else { return (None, Some("OMEMO is not ready on this account yet".to_string())) };
            match method {
                "xmppSetEncryption" => {
                    let Some(buffer) = buffer else { return (None, Some("no such conversation".to_string())) };
                    let on = p_bool(params, "on", true);
                    let Some(jid) = buffer.remote_id.clone() else { return (None, Some("no such conversation".to_string())) };
                    if on {
                        // Only if there is somebody to encrypt to: turning it on and then failing every send is worse than saying no now.
                        let Ok(bare) = jid.parse::<tokio_xmpp::jid::BareJid>() else { return (None, Some("not an address".to_string())) };
                        if buffer.kind == "channel" {
                            match backend::xmpp::send::room_recipients(&handle, &bare).await {
                                Ok(people) if people.is_empty() => return (None, Some("there is nobody else in this room to encrypt to yet".to_string())),
                                Ok(_) => {}
                                Err(e) => return (None, Some(e)),
                            }
                        } else if backend::xmpp::omemo::usable_devices(&handle, &omemo, &bare, false).await.is_empty() {
                            return (None, Some(format!("{jid} has no device that can be encrypted to: they may not use OMEMO, or their devices are not trusted")));
                        }
                    }
                    {
                        let mut store = omemo.store();
                        if on {
                            store.state.enabled.insert(jid);
                        } else {
                            store.state.enabled.remove(&jid);
                        }
                        store.save();
                    }
                    state.runtime.set_buffer_encrypted(state, &buffer.id, on);
                    (Some(ok_node()), None)
                }
                "xmppOmemoDevices" => {
                    let mut out = Vec::new();
                    let me = handle.own();
                    let people: Vec<tokio_xmpp::jid::BareJid> = match p_str_opt(params, "jid").map(backend::xmpp::connect::normalise_jid) {
                        Some(Ok(j)) => vec![j, me.clone()],
                        _ => vec![me.clone()],
                    };
                    for person in &people {
                        for device in backend::xmpp::omemo::devices_of(&handle, &omemo, person, true).await {
                            let omemo2 = backend::xmpp::omemo::speaks_v2(&omemo, person.as_str(), device);
                            let store = omemo.store();
                            let key = backend::xmpp::omemo::store::key(person.as_str(), device);
                            let identity = store.state.identities.get(&key).cloned().unwrap_or_default();
                            out.push(serde_json::json!({
                                "jid": person.to_string(), "device": device, "own": device == store.state.device_id && *person == me,
                                "fingerprint": backend::xmpp::omemo::store::Store::fingerprint(&identity), "known": !identity.is_empty(),
                                "trust": store.trust_of(person.as_str(), device), "omemo2": omemo2,
                            }));
                        }
                    }
                    let store = omemo.store();
                    let own_key = store.identity().public;
                    let own = backend::xmpp::omemo::curve::hex(&own_key);
                    // This device's verification links (and their QR codes): the form most clients scan, and XEP-0434's, which
                    // also vouches for this account's other verified devices.
                    let others: Vec<[u8; 32]> = store.verified().into_iter().filter(|(j, ..)| *j == me.as_str()).map(|(.., k)| k).collect();
                    let (uri, trust_uri) = backend::xmpp::omemo::atm::own_uris(me.as_str(), store.state.device_id, &own_key, &others);
                    let qr = backend::xmpp::omemo::atm::qr_svg(&uri);
                    let trust_qr = backend::xmpp::omemo::atm::qr_svg(&trust_uri);
                    (Some(serde_json::json!({ "deviceId": store.state.device_id, "fingerprint": backend::xmpp::omemo::store::Store::fingerprint(&own), "devices": out, "uri": uri, "qr": qr, "trustUri": trust_uri, "trustQr": trust_qr })), None)
                }
                // A verification link (scanned or pasted): the keys it vouches for are verified (those it distrusts distrusted), now
                // for devices already seen, when they are seen otherwise; then the devices that should know are told (ATM).
                "xmppOmemoVerifyUri" => {
                    let Some(uri) = p_str_opt(params, "uri") else { return (None, Some("xmppOmemoVerifyUri requires \"uri\"".to_string())) };
                    let Some((owner, keys)) = backend::xmpp::omemo::atm::parse_uri(uri) else {
                        return (None, Some("That is not an OMEMO verification link (xmpp:…?omemo-sid-…, or a trust-message link for OMEMO 2)".to_string()));
                    };
                    let Ok(owner_jid) = backend::xmpp::connect::normalise_jid(&owner) else { return (None, Some("the link's address is not valid".to_string())) };
                    backend::xmpp::omemo::learn_identities(&handle, &omemo, &owner_jid).await;
                    let (mut verified, mut distrusted, mut waiting) = (0, 0, 0);
                    for (k, trust) in keys.trust.iter().map(|k| (*k, true)).chain(keys.distrust.iter().map(|k| (*k, false))) {
                        let devices = omemo.store().decide_key(owner_jid.as_str(), &k, trust);
                        match (devices.is_empty(), trust) {
                            (true, _) => waiting += 1,
                            (false, true) => verified += devices.len(),
                            (false, false) => distrusted += devices.len(),
                        }
                        if !devices.is_empty() {
                            let (h, o) = (handle.clone(), owner_jid.clone());
                            tokio::spawn(async move { backend::xmpp::send::atm_announce(&h, &o, k, trust).await });
                        }
                    }
                    (Some(serde_json::json!({ "jid": owner_jid.to_string(), "verified": verified, "distrusted": distrusted, "waiting": waiting })), None)
                }
                // A broken session is replaced by hand (XEP-0384: never on its own): every session with the person's devices.
                "xmppOmemoReset" => {
                    let Some(Ok(jid)) = p_str_opt(params, "jid").map(backend::xmpp::connect::normalise_jid) else { return (None, Some("xmppOmemoReset requires \"jid\"".to_string())) };
                    match backend::xmpp::send::omemo_reset(&handle, &jid).await {
                        Ok(n) => (Some(serde_json::json!({ "devices": n })), None),
                        Err(e) => (None, Some(e)),
                    }
                }
                _ => {
                    let (Some(jid), Some(device), Some(trust)) = (p_str_opt(params, "jid"), params.get("device").and_then(|v| v.as_u64()), p_str_opt(params, "trust")) else {
                        return (None, Some("xmppOmemoTrust requires \"jid\", \"device\" and \"trust\"".to_string()));
                    };
                    let trust = match trust {
                        "trusted" => backend::xmpp::omemo::store::Trust::Trusted,
                        "verified" => backend::xmpp::omemo::store::Trust::Verified,
                        "untrusted" => backend::xmpp::omemo::store::Trust::Untrusted,
                        _ => return (None, Some("trust is trusted, verified or untrusted".to_string())),
                    };
                    omemo.store().set_trust(jid, device as u32, trust);
                    // Verified or distrusted by hand: the devices that should know are told (ATM). Blind trust is not news.
                    let identity = omemo.store().state.identities.get(&backend::xmpp::omemo::store::key(jid, device as u32)).and_then(|h| backend::xmpp::omemo::curve::unhex(h)).and_then(|b| <[u8; 32]>::try_from(b).ok());
                    if let (Some(k), Ok(owner), true) = (identity, jid.parse::<tokio_xmpp::jid::BareJid>(), trust != backend::xmpp::omemo::store::Trust::Trusted) {
                        let h = handle.clone();
                        tokio::spawn(async move { backend::xmpp::send::atm_announce(&h, &owner, k, trust == backend::xmpp::omemo::store::Trust::Verified).await });
                    }
                    (Some(ok_node()), None)
                }
            }
        }

        // Whether anybody is looking (client state indication): every XMPP account tells its server.
        "xmppSetActive" => {
            let active = p_bool(params, "active", true);
            for account in state.accounts.all_xmpp() {
                if let Some(handle) = state.runtime.xmpp_handle(&account.account_id()) {
                    handle.set_active(active);
                } else {
                    // Not connected yet: it will be told when it is.
                }
            }
            (Some(ok_node()), None)
        }

        // The account's own picture: a file, or nothing to take it off.
        "xmppSetAvatar" => {
            let Some(account_id) = p_str_opt(params, "accountId") else { return (None, Some("xmppSetAvatar requires \"accountId\"".to_string())) };
            let Some(handle) = state.runtime.xmpp_handle(account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
            match backend::xmpp::avatars::set_own(&handle, p_str(params, "path", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A new password for an account the server stopped accepting one for.
        "setXmppPassword" => {
            let (Some(account_id), Some(password)) = (p_str_opt(params, "accountId"), p_str_opt(params, "password")) else {
                return (None, Some("setXmppPassword requires \"accountId\" and \"password\"".to_string()));
            };
            let password = password.to_string();
            match state.accounts.mutate_xmpp(account_id, move |a| {
                // A new password starts the sign-in over: the token and the floor belonged to the old one.
                a.password = password;
                a.fast_token.clear();
                a.fast_mechanism.clear();
                a.fast_expiry.clear();
                a.sasl_floor.clear();
            }) {
                Ok(true) => {
                    if let Some(config) = state.accounts.get_xmpp(account_id) {
                        backend::xmpp::spawn(state.clone(), config);
                    }
                    (Some(ok_node()), None)
                }
                Ok(false) => (None, Some("no such account".to_string())),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The second factor Stoat asked for, for a sign-in that is waiting.
        "submitStoatCode" => {
            let (Some(login_id), Some(value)) = (p_str_opt(params, "loginId"), p_str_opt(params, "value")) else {
                return (None, Some("submitStoatCode requires \"loginId\" and \"value\"".to_string()));
            };
            match backend::stoat::login::submit_code(login_id, value) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Linking Signal: a QR code to scan with Signal on the phone that has the account (backend/signal/link.rs). An id
        // now and the rest as events.
        "addSignalAccount" => {
            let route = match capture_sign_in_route(state, "signal", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let link_id = format!("signal-{}", crate::model::next_message_id());
            backend::signal::link::start(state.clone(), link_id.clone(), route);
            (Some(serde_json::json!({ "loginId": link_id })), None)
        }

        // The devices linked to a Signal account, and renaming this one. Signal lets only the phone remove another device.
        "signalDevices" | "renameSignalDevice" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"accountId\"")));
            };
            if method == "signalDevices" {
                return match backend::signal::send::devices(state, account_id).await {
                    Ok(rows) => (Some(serde_json::to_value(rows).unwrap_or_default()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::signal::send::rename_device(state, account_id, p_str(params, "name", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "listSignalStickers" | "sendSignalSticker" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"bufferId\"")));
            };
            let result = if method == "listSignalStickers" {
                backend::signal::send::stickers(state, &buffer).await
            } else {
                backend::signal::send::sticker(state, &buffer, p_str(params, "id", "")).await.map(|()| ok_node())
            };
            match result {
                Ok(value) => (Some(value), None),
                Err(e) => (None, Some(e)),
            }
        }

        "sendSignalGif" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id.starts_with("signal:")) else {
                return (None, Some("sendSignalGif requires a Signal \"bufferId\"".to_string()));
            };
            match backend::signal::send::gif(state, &buffer, p_str(params, "url", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "signalGroup" | "signalGroupInfo" | "signalSetTimer" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"bufferId\"")));
            };
            let result = match method {
                "signalGroupInfo" => backend::signal::send::group_info(state, &buffer).await,
                "signalSetTimer" => backend::signal::send::set_timer(state, &buffer, params.get("seconds").and_then(|v| v.as_u64()).unwrap_or(0) as u32).await.map(|()| ok_node()),
                _ => backend::signal::send::edit_group(state, &buffer, params).await.map(|()| ok_node()),
            };
            match result {
                Ok(value) => (Some(value), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A view-once picture: opened (the file to show, and from then on it is gone), and the shown file taken away.
        "openSignalViewOnce" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id.starts_with("signal:")) else {
                return (None, Some("openSignalViewOnce requires a Signal \"bufferId\"".to_string()));
            };
            let Some(handle) = state.runtime.signal_handle(&buffer.account_id) else {
                return (None, Some("that Signal account is not connected".to_string()));
            };
            match backend::signal::viewonce::open(state, &handle, p_str(params, "messageId", "")).await {
                Ok(value) => (Some(value), None),
                Err(e) => (None, Some(e)),
            }
        }
        "signalConnections" => match backend::signal::send::connections(state, p_str(params, "accountId", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalStoryLists" => match backend::signal::send::story_lists(state, p_str(params, "accountId", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        // To a group (by its conversation) or to My Story / a custom list (by account and list id).
        "postSignalStory" if p_str_opt(params, "listId").is_some() => {
            match backend::signal::send::post_story_to_list(state, p_str(params, "accountId", ""), p_str(params, "listId", ""), p_str(params, "text", ""), p_str_opt(params, "path")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        "postSignalStory" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id.starts_with("signal:")) else {
                return (None, Some("postSignalStory requires a Signal \"bufferId\"".to_string()));
            };
            let replies = params.get("allowReplies").and_then(|v| v.as_bool()).unwrap_or(true);
            match backend::signal::send::post_story(state, &buffer, p_str(params, "text", ""), p_str_opt(params, "path"), replies).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        "signalSendLocation" | "signalSendContact" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)).filter(|b| b.account_id.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"bufferId\"")));
            };
            let list = |name: &str| -> Vec<String> { params.get(name).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default() };
            let result = if method == "signalSendLocation" {
                backend::signal::send::location(state, &buffer, p_str(params, "place", ""), p_str(params, "label", "")).await
            } else {
                match backend::signal::send::contact_card(p_str(params, "name", ""), &list("numbers"), &list("emails"), p_str(params, "organization", "")) {
                    Ok(card) => backend::signal::send::contact(state, &buffer, card).await,
                    Err(e) => Err(e),
                }
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        // What an edited message said before, oldest first, with when each was replaced. Any service.
        "signalStickerPackFromMessage" => match backend::signal::sticker_packs::install_from_message(state, p_str(params, "bufferId", ""), p_str(params, "messageId", "")).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "signalSendAgain" => match backend::signal::missed::send_again(state, p_str(params, "bufferId", ""), p_str(params, "messageId", "")).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "signalFolders" | "signalProfiles" => {
            let account_id = p_str(params, "accountId", "");
            let Some(handle) = state.runtime.signal_handle(account_id) else {
                return (None, Some("that Signal account is not connected".to_string()));
            };
            let kept = backend::signal::storage::current(account_id, &handle.store);
            if method == "signalFolders" {
                (Some(backend::signal::storage::folders_for_window(state, account_id, &kept)), None)
            } else {
                let list: Vec<serde_json::Value> = kept.notification_profiles.iter().map(|p| serde_json::json!({ "id": p.id.to_string(), "name": p.name, "emoji": p.emoji, "scheduled": p.scheduled, "start": p.start, "end": p.end, "days": p.days, "allowMentions": p.allow_mentions, "allowed": p.allowed.len() })).collect();
                (Some(serde_json::json!({ "profiles": list })), None)
            }
        }
        "signalStickerPacks" => match backend::signal::sticker_packs::list(state, p_str(params, "accountId", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalStickerPackLink" => match backend::signal::sticker_packs::from_link(state, p_str(params, "accountId", ""), p_str(params, "link", ""), true).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "signalRemoveStickerPack" => match backend::signal::sticker_packs::remove(state, p_str(params, "accountId", ""), p_str(params, "packId", "")).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "getEditHistory" => match state.store.edit_history(p_str(params, "bufferId", ""), p_str(params, "messageId", "")) {
            Ok(rows) => (Some(serde_json::json!(rows.into_iter().map(|(body, ts)| serde_json::json!({ "body": body, "replacedAt": ts })).collect::<Vec<_>>())), None),
            Err(e) => (None, Some(format!("{e:#}"))),
        },
        "signalUsername" => match backend::signal::send::username(state, p_str(params, "accountId", ""), params).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalUsernameLink" => match backend::signal::send::username_link(state, p_str(params, "accountId", "")) {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalCreateStoryList" => {
            let people: Vec<String> = params.get("people").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            match backend::signal::send::create_story_list(state, p_str(params, "accountId", ""), p_str(params, "name", ""), &people).await {
                Ok(id) => (Some(serde_json::json!({ "listId": id })), None),
                Err(e) => (None, Some(e)),
            }
        }
        "signalSharedChange" => match backend::signal::send::shared_change(state, p_str(params, "accountId", ""), params).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "signalSafetyQr" => match backend::signal::profile::safety_qr(state, p_str(params, "accountId", ""), p_str(params, "userId", "")) {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalCompareSafetyQr" => match backend::signal::profile::compare_safety_qr(state, p_str(params, "accountId", ""), p_str(params, "userId", ""), p_str(params, "picture", "")) {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalResetSession" => match backend::signal::send::reset_session(state, p_str(params, "accountId", ""), p_str(params, "userId", "")).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "signalCallEnded" => match backend::signal::calls::ended(
            state,
            p_str(params, "accountId", ""),
            p_str(params, "remote", ""),
            p_str(params, "callId", "0").parse().unwrap_or(0),
            p_bool(params, "video", false),
            p_bool(params, "incoming", false),
            p_bool(params, "accepted", false),
        ) {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "signalSendAnyway" => match backend::signal::send::send_anyway(state, p_str(params, "accountId", ""), p_str(params, "userId", "")) {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        // A linked account sealed into a file with a passphrase, and brought back from one (see signal::backup).
        "exportSignalAccount" => match backend::signal::backup::export(state, p_str(params, "accountId", ""), p_str(params, "path", ""), p_str(params, "passphrase", "")).await {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },
        "importSignalAccount" => match backend::signal::backup::import(state, p_str(params, "path", ""), p_str(params, "passphrase", "")).await {
            Ok(account_id) => (Some(serde_json::json!({ "accountId": account_id })), None),
            Err(e) => (None, Some(e)),
        },
        // RingRTC (in the app) places and takes Signal calls; the daemon carries their messages and fetches the relays.
        "signalCallSettings" => match backend::signal::calls::settings(state, p_str(params, "accountId", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalCallLinkJoinInfo" => match backend::signal::call_links::join_info(state, p_str(params, "accountId", ""), p_str(params, "rootKey", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalCallLinkCreateInfo" => match backend::signal::call_links::create_info(state, p_str(params, "accountId", ""), p_str(params, "rootKey", ""), p_str(params, "roomId", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalCallLinkSave" => match backend::signal::call_links::save(state, p_str(params, "accountId", ""), p_str(params, "rootKey", ""), p_str(params, "adminPasskey", "")).await {
            Ok(()) => (Some(serde_json::Value::Bool(true)), None),
            Err(e) => (None, Some(e)),
        },
        "signalCallLinkForget" => match backend::signal::call_links::forget(state, p_str(params, "accountId", ""), p_str(params, "rootKey", "")).await {
            Ok(()) => (Some(serde_json::Value::Bool(true)), None),
            Err(e) => (None, Some(e)),
        },
        "signalCallLinks" => match backend::signal::call_links::list(state, p_str(params, "accountId", "")) {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalGroupCallInfo" => match backend::signal::calls::group_info(state, p_str(params, "bufferId", "")).await {
            Ok(value) => (Some(value), None),
            Err(e) => (None, Some(e)),
        },
        "signalGroupCallBuffer" => match backend::signal::calls::group_buffer(state, p_str(params, "accountId", ""), p_str(params, "groupId", "")).await {
            Ok(value) => (Some(serde_json::json!({ "bufferId": value })), None),
            Err(e) => (None, Some(e)),
        },
        "signalSendGroupCallMessage" => {
            let message = params.get("message").cloned().unwrap_or_default();
            let recipients: Vec<String> = params.get("recipients").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
            match backend::signal::calls::send_to_group(state, p_str(params, "accountId", ""), p_str(params, "groupId", ""), &message, &recipients).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        "signalSendCallMessage" => {
            let message = params.get("message").cloned().unwrap_or_default();
            match backend::signal::calls::send(state, p_str(params, "accountId", ""), p_str(params, "to", ""), &message).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        // A Signal call ringing here is silenced (nothing is sent; it is answered or turned down on the phone).
        "silenceSignalCall" => (Some(serde_json::json!({ "silenced": backend::signal::calls::silence(state, p_str(params, "bufferId", "")) })), None),
        "closeSignalViewOnce" => match backend::signal::viewonce::close(p_str(params, "path", "")) {
            Ok(()) => (Some(ok_node()), None),
            Err(e) => (None, Some(e)),
        },

        "signalCreateGroup" | "signalGroupLinkInfo" | "signalJoinGroupLink" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"accountId\"")));
            };
            let result = match method {
                "signalCreateGroup" => {
                    let members: Vec<String> = params.get("userIds").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
                    backend::signal::send::create_group(state, account_id, p_str(params, "title", ""), &members).await.map(|id| serde_json::json!({ "bufferId": id }))
                }
                "signalGroupLinkInfo" => backend::signal::send::link_info(state, account_id, p_str(params, "link", "")).await,
                _ => backend::signal::send::join_link(state, account_id, p_str(params, "link", "")).await.map(|id| serde_json::json!({ "bufferId": id, "waiting": id.is_none() })),
            };
            match result {
                Ok(value) => (Some(value), None),
                Err(e) => (None, Some(e)),
            }
        }

        "signalOwnProfile" | "signalSetProfile" | "signalSettings" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"accountId\"")));
            };
            let result = if method == "signalOwnProfile" {
                backend::signal::send::own_profile(state, account_id).await
            } else if method == "signalSettings" {
                backend::signal::send::settings(state, account_id).await
            } else {
                backend::signal::send::set_profile(state, account_id, params).await.map(|()| ok_node())
            };
            match result {
                Ok(value) => (Some(value), None),
                Err(e) => (None, Some(e)),
            }
        }

        "signalBlock" | "signalVerify" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"accountId\"")));
            };
            let on = |name: &str| params.get(name).and_then(|v| v.as_bool()).unwrap_or(true);
            let result = if method == "signalBlock" {
                backend::signal::send::block(state, account_id, p_str(params, "id", ""), on("blocked")).await
            } else {
                backend::signal::send::verify(state, account_id, p_str(params, "userId", ""), on("verified")).await
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "signalRequests" | "signalAnswerRequest" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("signal:")) else {
                return (None, Some(format!("{method} requires a Signal \"accountId\"")));
            };
            if method == "signalRequests" {
                return match backend::signal::send::requests(state, account_id).await {
                    Ok(listing) => (Some(listing), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::signal::send::answer_request(state, account_id, p_str(params, "id", ""), p_str(params, "answer", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "cancelSignalLink" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::signal::link::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        // The second factor Fluxer asked for, for a sign-in that is waiting.
        "submitFluxerCode" => {
            let (Some(login_id), Some(value)) = (p_str_opt(params, "loginId"), p_str_opt(params, "value")) else {
                return (None, Some("submitFluxerCode requires \"loginId\" and \"value\"".to_string()));
            };
            match backend::fluxer::login::submit_code(login_id, value) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "submitMattermostCode" => {
            let (Some(login_id), Some(value)) = (p_str_opt(params, "loginId"), p_str_opt(params, "value")) else {
                return (None, Some("submitMattermostCode requires \"loginId\" and \"value\"".to_string()));
            };
            match backend::mattermost::login::submit_code(login_id, value) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "cancelMattermostLogin" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::mattermost::login::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        "cancelFluxerLogin" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::fluxer::login::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        "cancelStoatLogin" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::stoat::login::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        // The code Telegram sent, and the cloud password it may ask for next, for a sign-in that is waiting.
        "submitTelegramCode" | "submitTelegramPassword" => {
            let (Some(login_id), Some(value)) = (p_str_opt(params, "loginId"), p_str_opt(params, "value")) else {
                return (None, Some(format!("{method} requires \"loginId\" and \"value\"")));
            };
            let given = if method == "submitTelegramCode" { backend::telegram::login::submit_code(login_id, value) } else { backend::telegram::login::submit_password(login_id, value) };
            match given {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "cancelTelegramLogin" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::telegram::login::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        // The form was closed with a sign-in still waiting.
        "cancelSteamLogin" => {
            if let Some(login_id) = p_str_opt(params, "loginId") {
                backend::steam::login::cancel(login_id);
            }
            (Some(ok_node()), None)
        }

        // Friendships. Asking and accepting are one message to Steam; so are
        // declining, withdrawing and ending.
        "steamAddFriend" => {
            let (Some(account_id), Some(target)) = (p_str_opt(params, "accountId"), p_str_opt(params, "target")) else {
                return (None, Some("steamAddFriend requires \"accountId\" and \"target\"".to_string()));
            };
            let Some(link) = state.runtime.steam_link(account_id) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            let target = match backend::steam::friendship::parse_target(target) {
                Ok(t) => t,
                Err(e) => return (None, Some(e)),
            };
            match backend::steam::friendship::add(&link, &target).await {
                Ok(added) => (Some(serde_json::json!({ "steamid": added.steamid.to_string(), "name": added.name })), None),
                Err(e) => (None, Some(e)),
            }
        }

        "steamAnswerFriendRequest" => {
            let (Some(account_id), Some(steamid)) = (p_str_opt(params, "accountId"), p_str_opt(params, "steamid").and_then(|t| t.parse::<u64>().ok())) else {
                return (None, Some("steamAnswerFriendRequest requires \"accountId\" and \"steamid\"".to_string()));
            };
            let Some(link) = state.runtime.steam_link(account_id) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            let result = if p_bool(params, "accept", false) {
                backend::steam::friendship::add(&link, &backend::steam::friendship::Target::Id(steamid)).await.map(|_| ())
            } else {
                backend::steam::friendship::remove(&link, steamid)
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "steamRemoveFriend" => {
            let (Some(account_id), Some(steamid)) = (p_str_opt(params, "accountId"), p_str_opt(params, "steamid").and_then(|t| t.parse::<u64>().ok())) else {
                return (None, Some("steamRemoveFriend requires \"accountId\" and \"steamid\"".to_string()));
            };
            let Some(link) = state.runtime.steam_link(account_id) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            match backend::steam::friendship::remove(&link, steamid) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The groups the account has sorted its friends into, as Steam holds them.
        "steamFriendGroups" => match p_str_opt(params, "accountId") {
            None => (None, Some("steamFriendGroups requires \"accountId\"".to_string())),
            Some(account_id) => (Some(backend::steam::groups::held(account_id).to_json()), None),
        },

        // What the account is - limited or not, Family View, the text filter, who may
        // see what - and where it is signed in, which can be ended from here.
        "steamAccountFacts" => match p_str_opt(params, "accountId") {
            None => (None, Some("steamAccountFacts requires \"accountId\"".to_string())),
            Some(account_id) => (Some(backend::steam::account::held(account_id).to_json()), None),
        },
        "steamSessions" | "steamRevokeSession" => {
            use backend::steam::account;
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some(format!("{method} requires \"accountId\"")));
            };
            let (Some(link), Some(config)) = (state.runtime.steam_link(account_id), state.accounts.get_steam(account_id)) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            if method == "steamRevokeSession" {
                let Some(token_id) = p_str_opt(params, "tokenId").and_then(|t| t.parse::<u64>().ok()) else {
                    return (None, Some("steamRevokeSession requires \"tokenId\"".to_string()));
                };
                if let Err(e) = account::revoke(&link, config.steamid, token_id).await {
                    return (None, Some(e));
                }
            }
            match account::sessions(&link).await {
                Ok(list) => (
                    Some(serde_json::json!(list
                        .iter()
                        .map(|s| serde_json::json!({ "tokenId": s.id.to_string(), "description": s.description, "platform": s.platform, "lastSeen": s.last_seen, "place": s.place, "current": s.current }))
                        .collect::<Vec<_>>())),
                    None,
                ),
                Err(e) => (None, Some(e)),
            }
        }

        // Who the account has blocked, and lifting a block: a blocked person has no
        // conversation to do it from.
        "steamBlockedList" => match p_str_opt(params, "accountId") {
            None => (None, Some("steamBlockedList requires \"accountId\"".to_string())),
            Some(account_id) => (Some(backend::steam::blocked::held(account_id)), None),
        },
        "steamUnblock" => {
            let (Some(account_id), Some(friend)) = (p_str_opt(params, "accountId"), p_str_opt(params, "steamid").and_then(backend::steam::groups::friend_of)) else {
                return (None, Some("steamUnblock requires \"accountId\" and \"steamid\"".to_string()));
            };
            let Some(link) = state.runtime.steam_link(account_id) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            match backend::steam::prefs::block(&link, friend, false).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The links this account gives out for others to add it by: listed, made, taken back.
        "steamInviteLinks" => {
            use backend::steam::invites;
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("steamInviteLinks requires \"accountId\"".to_string()));
            };
            let (Some(link), Some(config)) = (state.runtime.steam_link(account_id), state.accounts.get_steam(account_id)) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            let (steamid, token) = (config.steamid, config.refresh_token.as_str());
            let result = match p_str_opt(params, "action").unwrap_or("list") {
                "create" => invites::create(&link, account_id, steamid, token).await.map(|_| ()),
                "revoke" => invites::revoke(&link, account_id, steamid, token, p_str_opt(params, "token").unwrap_or_default()).await,
                _ => Ok(()),
            };
            match result {
                Err(e) => (None, Some(e)),
                // Always the list as it is now, so the window need not guess what a change did.
                Ok(()) => match invites::list(&link, account_id, steamid, token).await {
                    Ok(links) => (Some(serde_json::json!(links.iter().map(|l| serde_json::json!({ "token": l.token, "link": l.link, "created": l.created, "lastsSeconds": l.lasts_seconds })).collect::<Vec<_>>())), None),
                    Err(e) => (None, Some(e)),
                },
            }
        }

        // Changes one: a friend into or out of a group, or the group itself - made,
        // renamed or deleted. Answers with the number of a group that was made.
        // The chat groups of a Steam account, whole: for the settings that edit them.
        "steamChatGroups" => match p_str_opt(params, "accountId") {
            None => (None, Some("steamChatGroups requires \"accountId\"".to_string())),
            Some(account_id) => (Some(backend::steam::chatgroups::to_json(account_id, p_str_opt(params, "groupId").and_then(|g| g.parse().ok()))), None),
        },
        // The groups friends have invited a Steam account to, waiting on an answer.
        "steamGroupInvites" => match p_str_opt(params, "accountId") {
            None => (None, Some("steamGroupInvites requires \"accountId\"".to_string())),
            Some(account_id) => (Some(serde_json::Value::Array(backend::steam::chatgroups::invites_json(account_id))), None),
        },
        // Who is in the voice rooms of a Steam group.
        "steamVoiceRooms" => match (p_str_opt(params, "accountId"), p_str_opt(params, "groupId").and_then(|g| g.parse().ok())) {
            (Some(account_id), Some(group)) => (Some(backend::steam::chatgroups::voice_rooms(account_id, group)), None),
            _ => (None, Some("steamVoiceRooms requires \"accountId\" and \"groupId\"".to_string())),
        },
        // One call of Steam's voice signalling: see backend/steam/voice.rs.
        "steamVoice" => match p_str_opt(params, "accountId") {
            None => (None, Some("steamVoice requires \"accountId\"".to_string())),
            Some(account_id) => {
                // Starting or taking a call (or a room's voice) on an account routed through Tor would send its media around Tor.
                let starts = matches!(params["op"].as_str(), Some("initiate" | "requestCall" | "joinRoom")) || (params["op"].as_str() == Some("answerCall") && params["accept"].as_bool().unwrap_or(true));
                if let Some(why) = crate::net::route::router().call_refusal(account_id).filter(|_| starts) {
                    return (None, Some(why));
                }
                match backend::steam::voice::act(state, account_id, params).await {
                    Ok(done) => (Some(done), None),
                    Err(e) => (None, Some(e)),
                }
            }
        },
        "steamChatGroupAction" => {
            use backend::steam::chatgroups::Action;
            let (Some(account_id), Some(what)) = (p_str_opt(params, "accountId"), p_str_opt(params, "action")) else {
                return (None, Some("steamChatGroupAction requires \"accountId\" and \"action\"".to_string()));
            };
            let number = |key: &str| p_str_opt(params, key).and_then(|v| v.parse::<u64>().ok());
            let text = |key: &str| p_str(params, key, "").to_string();
            let group = number("groupId");
            let action = match (what, group) {
                ("create", _) => Action::Create { name: text("name") },
                ("join", _) => Action::Join { invite: text("invite") },
                ("acceptInvite", Some(group)) => Action::AcceptInvite { group },
                ("dismissInvite", Some(group)) => Action::DismissInvite { group },
                ("leave", Some(group)) => Action::Leave { group },
                ("rename", Some(group)) => Action::Rename { group, name: text("name") },
                ("tagline", Some(group)) => Action::Tagline { group, text: text("text") },
                ("createRoom", Some(group)) => Action::CreateRoom { group, name: text("name"), voice: p_bool(params, "voice", false) },
                ("renameRoom", Some(group)) => match number("roomId") {
                    Some(room) => Action::RenameRoom { group, room, name: text("name") },
                    None => return (None, Some("renameRoom needs \"roomId\"".to_string())),
                },
                ("deleteRoom", Some(group)) => match number("roomId") {
                    Some(room) => Action::DeleteRoom { group, room },
                    None => return (None, Some("deleteRoom needs \"roomId\"".to_string())),
                },
                ("kick", Some(group)) => match number("steamid") {
                    Some(who) => Action::Kick { group, who, seconds: p_i64(params, "seconds", 3600) as i32 },
                    None => return (None, Some("kick needs \"steamid\"".to_string())),
                },
                ("ban", Some(group)) => match number("steamid") {
                    Some(who) => Action::Ban { group, who, banned: p_bool(params, "banned", true) },
                    None => return (None, Some("ban needs \"steamid\"".to_string())),
                },
                ("mute", Some(group)) => match number("steamid") {
                    Some(who) => Action::Mute { group, who, seconds: p_i64(params, "seconds", 600) as i32 },
                    None => return (None, Some("mute needs \"steamid\"".to_string())),
                },
                ("inviteFriend", Some(group)) => match number("steamid") {
                    Some(who) => Action::InviteFriend { group, who },
                    None => return (None, Some("inviteFriend needs \"steamid\"".to_string())),
                },
                ("makeInvite", Some(group)) => Action::MakeInvite { group, seconds: p_i64(params, "seconds", 0).max(0) as u32 },
                ("revokeInvite", Some(group)) => Action::RevokeInvite { group, code: text("code") },
                ("links", Some(group)) => Action::Links { group },
                ("notify", Some(group)) => Action::Notify { group, level: params.get("level").and_then(|v| v.as_i64()).map(|l| l as i32), muted: params.get("muted").and_then(|v| v.as_bool()) },
                ("bans", Some(group)) => Action::Bans { group },
                ("avatar", Some(group)) => Action::Avatar { group, path: text("path") },
                ("dismissNotices", Some(group)) => Action::DismissNotices { group },
                ("createRole", Some(group)) => Action::CreateRole { group, name: text("name") },
                ("renameRole", Some(group)) => match number("roleId") {
                    Some(role) => Action::RenameRole { group, role, name: text("name") },
                    None => return (None, Some("renameRole needs \"roleId\"".to_string())),
                },
                ("deleteRole", Some(group)) => match number("roleId") {
                    Some(role) => Action::DeleteRole { group, role },
                    None => return (None, Some("deleteRole needs \"roleId\"".to_string())),
                },
                ("roleActions", Some(group)) => match number("roleId") {
                    Some(role) => Action::RoleActions { group, role },
                    None => return (None, Some("roleActions needs \"roleId\"".to_string())),
                },
                ("setRoleActions", Some(group)) => match number("roleId") {
                    Some(role) => Action::SetRoleActions { group, role, actions: backend::steam::chatgroups::actions_of(role, params.get("actions").unwrap_or(&serde_json::Value::Null)) },
                    None => return (None, Some("setRoleActions needs \"roleId\"".to_string())),
                },
                ("giveRole" | "takeRole", Some(group)) => match (number("steamid"), number("roleId")) {
                    (Some(who), Some(role)) if what == "giveRole" => Action::GiveRole { group, who, role },
                    (Some(who), Some(role)) => Action::TakeRole { group, who, role },
                    _ => return (None, Some("giving or taking a role needs \"steamid\" and \"roleId\"".to_string())),
                },
                _ => return (None, Some("that is not something a Steam group can be asked to do".to_string())),
            };
            match backend::steam::chatgroups::act(state, account_id, action).await {
                Ok(done) => (Some(done), None),
                Err(e) => (None, Some(e)),
            }
        }
        "steamGroupChange" => {
            use backend::steam::groups::{self, Change};
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("steamGroupChange requires \"accountId\"".to_string()));
            };
            let friend = p_str_opt(params, "steamid").and_then(groups::friend_of);
            let group = params.get("groupId").and_then(|v| v.as_i64()).map(|g| g as i32);
            let name = p_str_opt(params, "name").map(|n| n.trim().chars().take(64).collect::<String>()).filter(|n| !n.is_empty());
            let what = match (p_str_opt(params, "action"), group, friend, name) {
                (Some("add"), Some(group), Some(friend), _) => Change::Add { group, friend },
                (Some("remove"), Some(group), Some(friend), _) => Change::Remove { group, friend },
                (Some("create"), _, friend, Some(name)) => Change::Create { name, friends: friend.into_iter().collect() },
                (Some("rename"), Some(group), _, Some(name)) => Change::Rename { group, name },
                (Some("delete"), Some(group), _, _) => Change::Delete { group },
                _ => return (None, Some("steamGroupChange needs an action and what it is about".to_string())),
            };
            let (Some(link), Some(config)) = (state.runtime.steam_link(account_id), state.accounts.get_steam(account_id)) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            match groups::change(state, &link, account_id, config.steamid, what).await {
                Ok(made) => (Some(serde_json::json!({ "ok": true, "groupId": made })), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Steam's warning about a conversation has been seen: it is not raised again.
        "steamDismissNotice" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) else {
                return (None, Some("steamDismissNotice requires a known \"bufferId\"".to_string()));
            };
            // A room of a group: the warning is about somebody in the group.
            if let Some((group, _)) = backend::steam::chatgroups::ids_of(&buffer).filter(|_| backend::steam::chatgroups::is_room(&buffer)) {
                return match backend::steam::chatgroups::act(state, &buffer.account_id, backend::steam::chatgroups::Action::DismissNotices { group }).await {
                    Ok(_) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            let friend = buffer.remote_id.as_deref().and_then(|id| id.parse::<u64>().ok());
            // The banner goes whether or not Steam can be told just now: it was
            // seen. Steam is told so that it is not raised again.
            if let Some(number) = friend.and_then(backend::steam::steamid::account_of) {
                backend::steam::notices::dismissed(state, &buffer.id, number, backend::steam::notices::SUSPICIOUS);
            } else {
                state.runtime.set_buffer_notice(state, &buffer.id, None);
            }
            match (state.runtime.steam_link(&buffer.account_id), friend) {
                (Some(link), Some(friend)) => match backend::steam::notices::dismiss(&link, friend, backend::steam::notices::SUSPICIOUS) {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                _ => (Some(ok_node()), None),
            }
        }

        // What this account keeps about a friend - what it calls them, whether
        // their messages notify it - and blocking them. By the conversation.
        "steamSetNickname" | "steamBlockFriend" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|id| state.runtime.get_buffer(id)) else {
                return (None, Some(format!("{method} requires a known \"bufferId\"")));
            };
            let Some(friend) = buffer.remote_id.as_deref().and_then(|id| id.parse::<u64>().ok()).filter(|id| backend::steam::steamid::account_of(*id).is_some()) else {
                return (None, Some("this conversation is not with a Steam account".to_string()));
            };
            let Some(link) = state.runtime.steam_link(&buffer.account_id) else {
                return (None, Some("this Steam account is not connected".to_string()));
            };
            let number = backend::steam::steamid::account_of(friend).unwrap_or_default();
            let done = match method {
                "steamSetNickname" => backend::steam::prefs::set_nickname(&link, number, p_str(params, "nickname", "")).await,
                _ => backend::steam::prefs::block(&link, friend, p_bool(params, "block", true)).await,
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "steamFriendRequests" => match p_str_opt(params, "accountId") {
            Some(account_id) => (Some(state.runtime.steam_requests(account_id)), None),
            None => (None, Some("steamFriendRequests requires \"accountId\"".to_string())),
        },

        "addKickAccount" => {
            let route = match capture_sign_in_route(state, "kick", params, None).await {
                Ok(r) => r,
                Err(e) => return (None, Some(e)),
            };
            let token = p_str_opt(params, "token")
                .map(backend::kick::api::bare_token)
                .filter(|t| !t.is_empty());
            let http = match backend::kick::api::client_routed(route.routed()) {
                Ok(c) => c,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            let username = match &token {
                Some(token) => match backend::kick::api::identity(&http, token).await {
                    Ok(who) => who.username.unwrap_or_default(),
                    Err(e) => return (None, Some(format!("{e:#}"))),
                },
                // A name rather than an empty one, because it becomes half the
                // account id and shows in the client as who this account is.
                None => "viewer".to_string(),
            };
            let existing = state.accounts.get_kick(&format!("kick:{username}"));
            let config = crate::accounts::KickAccountConfig {
                username,
                // Signing in again is not a reason to forget what this
                // account is called here.
                display_name: existing.as_ref().and_then(|e| e.display_name.clone()),
                token,
                // Signing in again keeps what was being watched, and keeps
                // knowing that the follows have already been read in. Losing
                // either to a re-login would be a poor trade for a refreshed
                // token - the second one would put back every channel the
                // person had closed.
                followed_synced: existing.as_ref().is_some_and(|e| e.followed_synced),
                use_tor: route.use_tor(),
                // Never strict at sign-in; the account store keeps an existing
                // account's strict routing across a re-login.
                strict_route: false,
                autojoin_channels: existing.as_ref().map(|e| e.autojoin_channels.clone()).unwrap_or_default(),
                notify_live_channels: existing.as_ref().map(|e| e.notify_live_channels.clone()).unwrap_or_default(),
                channels: existing.map(|e| e.channels).unwrap_or_default(),
            };
            match state.accounts.add_kick(config) {
                Ok(saved) => {
                    let id = saved.account_id();
                    backend::kick::spawn(state.clone(), saved);
                    (Some(serde_json::json!({ "accountId": id })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Moderation, for a Kick account that is a moderator of the channel.
        //
        // Kick is the authority and re-checks every one of these; what it
        // refuses comes back in its own words, which say far more than a
        // status code - not a moderator, no longer signed in, no such person.
        "moderateKickUser" => {
            let (account_id, buffer_id, username, action) = match (
                p_str_opt(params, "accountId"),
                p_str_opt(params, "bufferId"),
                p_str_opt(params, "username"),
                p_str_opt(params, "action"),
            ) {
                (Some(a), Some(b), Some(u), Some(action)) => (a, b, u, action),
                _ => {
                    return (
                        None,
                        Some("moderateKickUser requires \"accountId\", \"bufferId\", \"username\" and \"action\"".to_string()),
                    )
                }
            };
            let (http, token) = match kick_credential(state, account_id) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            let Some(slug) = state
                .runtime
                .kick_channel(buffer_id)
                .map(|c| c.slug)
                .or_else(|| {
                    state
                        .runtime
                        .get_buffer(buffer_id)
                        .filter(|b| b.account_id.starts_with("kick:") && b.kind == "channel")
                        .map(|b| b.name)
                })
            else {
                return (None, Some("that channel is not a Kick channel".to_string()));
            };
            // A timeout is a ban with an end on it, which is Kick's own model
            // and the distinction a moderator actually means.
            let minutes = params.get("minutes").and_then(|v| v.as_u64()).map(|m| m as u32);
            let result = match action {
                "ban" => backend::kick::api::ban(&http, &token, &slug, username, None).await,
                "timeout" => {
                    backend::kick::api::ban(&http, &token, &slug, username, Some(minutes.unwrap_or(10))).await
                }
                "unban" => backend::kick::api::unban(&http, &token, &slug, username).await,
                other => return (None, Some(format!("moderateKickUser does not know \"{other}\""))),
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Who may talk in a channel: followers only, subscribers only, and
        // how long between messages.
        //
        // Sent whole because that is what the endpoint takes, so the values
        // not being changed are read back from what the channel already is
        // rather than guessed - a caller turning on slow mode must not
        // silently turn off followers-only on the way.
        //
        // **Deliberately has no caller, and should not grow one.** Setting a
        // channel's chat mode is a broadcaster's own setting and belongs in
        // Kick's dashboard, which is where it is done and where the rest of
        // the settings beside it live (#167). Reading it is a different
        // question and is done: `ChatroomUpdatedEvent` keeps the mode current
        // (backend/kick/chat.rs) so this client can say why a message will
        // not send. Kept rather than deleted because it works and the
        // decision is about scope rather than about the code - and named here
        // so a later sweep for unreachable methods finds the reason instead
        // of re-filing the finding.
        "setKickChatMode" => {
            let (account_id, buffer_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId")) {
                (Some(a), Some(b)) => (a, b),
                _ => return (None, Some("setKickChatMode requires \"accountId\" and \"bufferId\"".to_string())),
            };
            let (http, token) = match kick_credential(state, account_id) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            let Some(channel) = state.runtime.kick_channel(buffer_id) else {
                return (None, Some("that channel is not being watched".to_string()));
            };
            let followers = p_bool(params, "followersOnly", channel.followers_only);
            let subscribers = p_bool(params, "subscribersOnly", channel.subscribers_only);
            let slow = match params.get("slowSeconds") {
                Some(serde_json::Value::Null) => None,
                Some(v) => v.as_u64().map(|s| s as u32).filter(|s| *s > 0),
                None => channel.slow_seconds,
            };
            match backend::kick::api::set_chat_mode(&http, &token, &channel.slug, followers, subscribers, slow).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Reads this account's Kick follows again, and starts watching any
        // that are new.
        //
        // Needed because the automatic one deliberately happens once. That
        // flag exists so closing a channel sticks, and the cost of it is that
        // a streamer followed later never appears - so this is the way to ask
        // for them, rather than the sync being made to run on every connect
        // and quietly undoing every channel somebody had closed.
        //
        // Adds only. Un-following on Kick does not close the buffer here: by
        // this point the list is the person's own, and a sync that removed
        // things would be the same overreach as one that put them back.
        // Following a channel, or stopping. Deliberately only following:
        // subscribing is money and raiding is a broadcaster's own gesture,
        // and neither belongs behind a chat client's button.
        //
        // Kick's follow list is also what this account's channel list syncs
        // from, so doing it here keeps that list editable from the place it
        // is read.
        // The viewer count for the channel somebody is looking at.
        //
        // Kick pushes a stream starting and stopping but never the count, and
        // the client is the only side that knows which channel is on screen -
        // so it asks, on its own clock, for that one channel.
        "refreshKickStream" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("refreshKickStream requires \"bufferId\"".to_string()));
            };
            // Twitch's channels answer the same question, in the same event.
            if buffer_id.starts_with("twitch:") {
                let (state, buffer_id) = (state.clone(), buffer_id.to_string());
                tokio::spawn(async move { backend::twitch::stream::refresh_one(&state, &buffer_id).await });
                return (Some(ok_node()), None);
            }
            if !state
                .runtime
                .get_buffer(buffer_id)
                .is_some_and(|b| b.account_id.starts_with("kick:") && b.kind == "channel")
            {
                return (None, Some("that is not a Kick channel".to_string()));
            }
            let (state, buffer_id) = (state.clone(), buffer_id.to_string());
            let force = params.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
            tokio::spawn(async move {
                if force {
                    backend::kick::refresh_stream_now(&state, &buffer_id).await;
                } else {
                    backend::kick::refresh_stream(&state, &buffer_id).await;
                }
            });
            (Some(ok_node()), None)
        }

        // A vote in the poll on screen. The answer Kick sends back is the
        // poll with the vote in it, so the card updates from the reply rather
        // than waiting for the broadcast that follows it.
        // Starting one, which nothing could do: polls have been readable and
        // votable since they were supported, and the first event had no way
        // to be sent.
        "startMatrixPoll" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("startMatrixPoll requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let Some(question) = p_str_opt(params, "question") else {
                return (None, Some("startMatrixPoll requires \"question\"".to_string()));
            };
            let answers: Vec<String> = params
                .get("answers")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            // Disclosed by default, which is what Element offers first: a
            // running tally is what most people mean by a poll, and a hidden
            // one is the deliberate choice.
            let disclosed = params.get("disclosed").and_then(Value::as_bool).unwrap_or(true);
            // Signal has no hidden tally; its choice is whether more than one answer may be picked.
            if buffer.account_id.starts_with("signal:") {
                let multiple = params.get("multiple").and_then(Value::as_bool).unwrap_or(false);
                return match backend::signal::send::start_poll(state, &buffer, question, &answers, multiple).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            if buffer.account_id.starts_with("telegram:") {
                return match backend::telegram::polls::start(state, &buffer, question, &answers, disclosed).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::matrix::start_poll(state, &buffer.account_id, buffer_id, question, &answers, disclosed).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "votePoll" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("votePoll requires \"bufferId\"".to_string()));
            };
            // Kick numbers its options and Matrix gives them ids of their
            // own, so this is read as whichever it is and handed back to
            // whichever service the conversation belongs to.
            let option_id = params.get("optionId").and_then(|v| v.as_i64()).unwrap_or(-1);
            // Matrix polls answer the same question through a different
            // door: a vote is an event in the room, not a call to an API.
            if let Some(buffer) = state.runtime.get_buffer(buffer_id) {
                if buffer.account_id.starts_with("matrix:") {
                    let Some(poll_id) = state.runtime.live_card(buffer_id, "poll").and_then(|c| c["id"].as_str().map(|s| s.to_string()))
                    else {
                        return (None, Some("there is no poll open here".to_string()));
                    };
                    let answer = p_str_opt(params, "answerId")
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| option_id.to_string());
                    return match backend::matrix::vote_in_poll(state, &buffer.account_id, buffer_id, &poll_id, &answer).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    };
                }

                // A Signal poll is a message too; the vote is a message naming it.
                if buffer.account_id.starts_with("signal:") {
                    // Several answers ("optionIds", for a poll that allows them - an empty list takes the vote back),
                    // else the one.
                    let choices: Vec<u32> = match params.get("optionIds").and_then(Value::as_array) {
                        Some(ids) => ids.iter().filter_map(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).filter_map(|n| u32::try_from(n).ok()).collect(),
                        None => match u32::try_from(option_id) {
                            Ok(choice) => vec![choice],
                            Err(_) => return (None, Some("votePoll requires \"optionId\"".to_string())),
                        },
                    };
                    return match backend::signal::send::vote(state, &buffer, &choices).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(e)),
                    };
                }

                // Discord's poll is part of a message, so the card's id is
                // the message id and the vote is addressed to it. Nothing
                // comes back but an acknowledgement: the recounted tally
                // arrives as a MESSAGE_UPDATE and redraws the card, the same
                // as anybody else's vote does.
                if buffer.account_id.starts_with("discord:") {
                    let Some(message_id) = state.runtime.live_card(buffer_id, "poll").and_then(|c| c["id"].as_str().map(|s| s.to_string()))
                    else {
                        return (None, Some("there is no poll open here".to_string()));
                    };
                    let answer = p_str_opt(params, "answerId")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(option_id);
                    return match backend::discord::vote_in_poll(state, &buffer.account_id, buffer_id, &message_id, answer).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    };
                }
            }
            if channel_account(state, buffer_id).starts_with("telegram:") {
                let (Some(choice), Some(buffer)) = (p_str_opt(params, "answerId"), state.runtime.get_buffer(buffer_id)) else {
                    return (None, Some("votePoll requires \"answerId\"".to_string()));
                };
                return match backend::telegram::polls::vote(state, &buffer, choice).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            if channel_account(state, buffer_id).starts_with("twitch:") {
                // Twitch's choices are named by ids of their own, which the window hands back as text.
                let Some(choice) = p_str_opt(params, "answerId") else {
                    return (None, Some("votePoll requires \"answerId\"".to_string()));
                };
                return match backend::twitch::points::vote_in_buffer(state, backend::twitch::gql::ROOT, buffer_id, choice).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            let Some(channel) = state.runtime.kick_channel(buffer_id) else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let (http, token) = match kick_credential(state, &channel_account(state, buffer_id)) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            match backend::kick::api::vote_poll(&http, &token, &channel.slug, option_id).await {
                Ok(poll) => {
                    backend::kick::announce_poll(state, buffer_id, Some(&poll));
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Points on an outcome. The answer carries the prediction with this
        // bet in it, so the card redraws from the reply rather than waiting
        // for the broadcast that follows.
        "betPrediction" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("betPrediction requires \"bufferId\"".to_string()));
            };
            let Some(option_id) = p_str_opt(params, "optionId") else {
                return (None, Some("betPrediction requires \"optionId\"".to_string()));
            };
            let amount = params.get("amount").and_then(|v| v.as_i64()).unwrap_or(0);
            if channel_account(state, buffer_id).starts_with("twitch:") {
                return match backend::twitch::points::bet_in_buffer(state, backend::twitch::gql::ROOT, buffer_id, option_id, amount.max(0) as u64).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            let Some(channel) = state.runtime.kick_channel(buffer_id) else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let (http, token) = match kick_credential(state, &channel_account(state, buffer_id)) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            match backend::kick::api::vote_prediction(&http, &token, &channel.slug, option_id, amount).await {
                Ok(answer) => {
                    let points = backend::kick::api::points(&http, &token, &channel.slug).await.ok();
                    match answer {
                        Some((prediction, vote)) => {
                            backend::kick::announce_prediction_card(state, buffer_id, &prediction, vote.as_ref(), points)
                        }
                        // Took the bet and said nothing useful about it: ask.
                        None => backend::kick::refresh_prediction(state, buffer_id).await,
                    }
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What a Kick channel trades for points, and this account's balance.
        //
        // Both in one answer because the plaque shows them together and asking
        // twice would draw a total that does not match the list beside it.
        "listKickRewards" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listKickRewards requires \"bufferId\"".to_string()));
            };
            let Some(slug) = state
                .runtime
                .kick_channel(buffer_id)
                .map(|c| c.slug)
                .or_else(|| {
                    state
                        .runtime
                        .get_buffer(buffer_id)
                        .filter(|b| b.account_id.starts_with("kick:") && b.kind == "channel")
                        .map(|b| b.name)
                })
            else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let (http, token) = match kick_credential(state, &channel_account(state, buffer_id)) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            let rewards = match backend::kick::api::rewards(&http, &slug).await {
                Ok(r) => r,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            // Best-effort: a balance that could not be read should not hide
            // the list of what it could have bought.
            let points = backend::kick::api::points(&http, &token, &slug).await.ok();
            (Some(serde_json::json!({ "rewards": rewards, "points": points })), None)
        }

        // Just the balance. Separate from `listKickRewards` because the two
        // change at different rates: what a channel offers is set up once and
        // edited rarely, while points tick up the whole time somebody watches.
        // The plaque polls this once a minute and asks for the rest only when
        // it is opened.
        // Saying a Kick channel is on screen, so watch time is earned for it.
        //
        // Told rather than inferred: only the window knows what is displayed,
        // and this is deliberately scoped to that - a chat buffer somebody has
        // open, or a channel whose video is playing. See backend/kick/watch.rs
        // for why claiming more would be both untrue and unwise.
        "setKickWatching" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("setKickWatching requires \"bufferId\"".to_string()));
            };
            let watching = params.get("watching").and_then(Value::as_bool).unwrap_or(false);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            // A channel that is not live has no broadcast to be watching, and
            // no livestream id to name one with.
            let live_id = watching
                .then(|| state.runtime.kick_stream(buffer_id).and_then(|s| s["livestreamId"].as_u64()))
                .flatten();
            state.runtime.set_kick_watching(&buffer.account_id, buffer_id, live_id);
            (Some(serde_json::json!({ "watching": live_id.is_some() })), None)
        }

        // A Twitch channel's points balance, as the person's twitch.tv session; only when asked for (see
        // backend/twitch/points.rs).
        "twitchPoints" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("twitchPoints requires \"bufferId\"".to_string()));
            };
            match backend::twitch::points::points_in_buffer(state, backend::twitch::gql::ROOT, buffer_id).await {
                Ok(p) => (Some(serde_json::json!({ "points": p.balance, "name": p.name })), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The window is playing a Twitch channel's video: told once a minute, and passed on to Twitch as the
        // player on twitch.tv does it (see backend/twitch/watch.rs).
        "reportTwitchWatching" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("reportTwitchWatching requires \"bufferId\"".to_string()));
            };
            match backend::twitch::watch::report(state, backend::twitch::gql::ROOT, backend::twitch::watch::PAGE_ROOT, buffer_id).await {
                Ok(sent) => (Some(serde_json::json!({ "sent": sent })), None),
                Err(e) => (None, Some(e)),
            }
        }

        // What a Twitch channel trades its points for, and spending them on one: the panel over the chat lists
        // them and a button redeems (see backend/twitch/points.rs).
        "listTwitchRewards" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listTwitchRewards requires \"bufferId\"".to_string()));
            };
            match backend::twitch::points::rewards_in_buffer(state, backend::twitch::gql::ROOT, buffer_id).await {
                Ok((rewards, points)) => {
                    let list: Vec<serde_json::Value> = rewards
                        .into_iter()
                        .map(|r| serde_json::json!({ "id": r.id, "title": r.title, "cost": r.cost, "description": r.prompt, "enabled": r.enabled, "paused": r.paused, "needsInput": r.needs_input, "color": r.color, "image": r.image, "unavailable": r.unavailable, "choices": r.choices.iter().map(|c| serde_json::json!({ "id": c.id, "label": c.label, "image": c.image, "group": c.group, "groupImage": c.group_image })).collect::<Vec<_>>() }))
                        .collect();
                    (Some(serde_json::json!({ "rewards": list, "points": points.balance, "name": points.name })), None)
                }
                Err(e) => (None, Some(e)),
            }
        }

        "redeemTwitchReward" => {
            let (Some(buffer_id), Some(reward_id)) = (p_str_opt(params, "bufferId"), p_str_opt(params, "rewardId")) else {
                return (None, Some("redeemTwitchReward requires \"bufferId\" and \"rewardId\"".to_string()));
            };
            match backend::twitch::points::redeem_in_buffer(state, backend::twitch::gql::ROOT, buffer_id, reward_id, p_str_opt(params, "input"), p_str_opt(params, "choice")).await {
                Ok(p) => (Some(serde_json::json!({ "points": p.balance })), None),
                Err(e) => (None, Some(e)),
            }
        }

        "kickPoints" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("kickPoints requires \"bufferId\"".to_string()));
            };
            let Some(slug) = state
                .runtime
                .kick_channel(buffer_id)
                .map(|c| c.slug)
                .or_else(|| {
                    state
                        .runtime
                        .get_buffer(buffer_id)
                        .filter(|b| b.account_id.starts_with("kick:") && b.kind == "channel")
                        .map(|b| b.name)
                })
            else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let (http, token) = match kick_credential(state, &channel_account(state, buffer_id)) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            match backend::kick::api::points(&http, &token, &slug).await {
                Ok(points) => (Some(serde_json::json!({ "points": points })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "redeemKickReward" => {
            let (Some(buffer_id), Some(reward_id)) = (p_str_opt(params, "bufferId"), p_str_opt(params, "rewardId")) else {
                return (None, Some("redeemKickReward requires \"bufferId\" and \"rewardId\"".to_string()));
            };
            let Some(slug) = state
                .runtime
                .kick_channel(buffer_id)
                .map(|c| c.slug)
                .or_else(|| {
                    state
                        .runtime
                        .get_buffer(buffer_id)
                        .filter(|b| b.account_id.starts_with("kick:") && b.kind == "channel")
                        .map(|b| b.name)
                })
            else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let account_id = channel_account(state, buffer_id);
            // Before anything is sent. A redeem spends points somebody earned
            // and shouts in a live chat, so a double click must cost nothing.
            if !backend::kick::api::redeem_allowed(&account_id) {
                return (None, Some("that was a moment ago - wait a second before redeeming again".to_string()));
            }
            let (http, token) = match kick_credential(state, &account_id) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            match backend::kick::api::redeem(&http, &token, &slug, reward_id).await {
                Ok(()) => {
                    let points = backend::kick::api::points(&http, &token, &slug).await.ok();
                    (Some(serde_json::json!({ "points": points })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Taking the poll down, which Kick allows the streamer and their
        // moderators and refuses to everybody else.
        //
        // A Matrix poll is closed rather than taken down, and a room can hold
        // several at once, so it is named by `pollId` - the card's own id.
        "endPoll" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("endPoll requires \"bufferId\"".to_string()));
            };
            if let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("signal:")) {
                let Some(poll_id) = p_str_opt(params, "pollId") else {
                    return (None, Some("endPoll requires \"pollId\" for a Signal poll".to_string()));
                };
                return match backend::signal::send::end_poll(state, &buffer, poll_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            if let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("telegram:")) {
                return match backend::telegram::polls::end(state, &buffer, p_str(params, "pollId", "")).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            if let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("matrix:")) {
                let Some(poll_id) = p_str_opt(params, "pollId") else {
                    return (None, Some("ending a Matrix poll needs its \"pollId\"".to_string()));
                };
                return match backend::matrix::end_poll(state, &buffer.account_id, buffer_id, poll_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            if let Some(buffer) = state.runtime.get_buffer(buffer_id).filter(|b| b.account_id.starts_with("discord:")) {
                let Some(poll_id) = p_str_opt(params, "pollId") else {
                    return (None, Some("ending a Discord poll needs its \"pollId\"".to_string()));
                };
                return match backend::discord::end_poll(state, &buffer.account_id, buffer_id, poll_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
            }
            let Some(channel) = state.runtime.kick_channel(buffer_id) else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let (http, token) = match kick_credential(state, &channel_account(state, buffer_id)) {
                Ok(pair) => pair,
                Err(e) => return (None, Some(e)),
            };
            match backend::kick::api::delete_poll(&http, &token, &channel.slug).await {
                Ok(()) => {
                    backend::kick::announce_poll(state, buffer_id, None);
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What this conversation has voted on before now.
        //
        // Read from storage rather than from memory: a poll outlives the
        // minute it was open, and "what did we vote on last night" is a
        // question asked after a restart more often than before one.
        "listPolls" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listPolls requires \"bufferId\"".to_string()));
            };
            let kind = p_str(params, "kind", "poll");
            let limit = params.get("limit").and_then(|v| v.as_i64()).unwrap_or(25).clamp(1, 200);
            match state.store.live_cards(buffer_id, kind, limit) {
                Ok(rows) => {
                    let cards: Vec<serde_json::Value> = rows
                        .into_iter()
                        .filter_map(|(body, ts)| {
                            let mut card: serde_json::Value = serde_json::from_str(&body).ok()?;
                            // When it was, which the card itself does not
                            // carry - it only ever knew how long it had left.
                            card["ts"] = serde_json::json!(ts);
                            Some(card)
                        })
                        .collect();
                    (Some(serde_json::json!(cards)), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "setKickFollowing" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("setKickFollowing requires \"bufferId\"".to_string()));
            };
            let follow = params.get("follow").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such conversation".to_string()));
            };
            let Some(channel) = state.runtime.kick_channel(buffer_id) else {
                return (None, Some("that is not a Kick channel".to_string()));
            };
            let Some(token) = state.accounts.get_kick(&buffer.account_id).and_then(|c| c.token).filter(|t| !t.is_empty())
            else {
                return (None, Some("sign in to Kick from Accounts to follow channels".to_string()));
            };
            let http = match backend::kick::api::client() {
                Ok(c) => c,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            match backend::kick::api::set_following(&http, &token, &channel.slug, follow).await {
                Ok(()) => {
                    // The header reads this, and it has just changed.
                    backend::kick::refresh_standing(state, buffer_id).await;
                    (Some(ok_node()), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "syncKickFollows" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("syncKickFollows requires \"accountId\"".to_string()));
            };
            let Some(cfg) = state.accounts.get_kick(account_id) else {
                return (None, Some("no such account".to_string()));
            };
            let Some(token) = cfg.token.as_deref().filter(|t| !t.is_empty()) else {
                return (None, Some("sign in to Kick from Accounts to read your follows".to_string()));
            };
            let http = match backend::kick::api::client() {
                Ok(c) => c,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };
            let followed = match backend::kick::api::followed(&http, token).await {
                Ok(f) => f,
                Err(e) => return (None, Some(format!("{e:#}"))),
            };

            let mut added: Vec<String> = Vec::new();
            for slug in followed {
                if added.len() >= backend::kick::MAX_FOLLOWED {
                    break;
                }
                if !cfg.channels.contains(&slug) && !added.contains(&slug) {
                    added.push(slug);
                }
            }

            let mut channels = cfg.channels.clone();
            for slug in &added {
                channels.push(slug.clone());
            }
            if !added.is_empty() {
                if let Err(e) = state.accounts.set_kick_channels(account_id, channels) {
                    return (None, Some(format!("{e:#}")));
                }
            }
            let connected = match state.runtime.kick_sender(account_id) {
                Some(sender) => {
                    for slug in &added {
                        state.runtime.ensure_buffer(state, account_id, slug, "channel");
                        if state.runtime.demand_register(state, account_id, slug) {
                            let _ = sender.send(backend::kick::Command::Connect(slug.clone(), None));
                        }
                    }
                    if !added.is_empty() {
                        let (state, http, account_id, token) = (state.clone(), http.clone(), account_id.to_string(), token.to_string());
                        tokio::spawn(async move {
                            backend::kick::refresh_followed_live_now(&state, &http, &account_id, &token).await;
                        });
                    }
                    true
                }
                None => false,
            };
            (Some(serde_json::json!({ "added": added.len(), "channels": added, "connected": connected })), None)
        }

        // Session verification (SAS - "compare emoji") + recovery key -
        // see backend/matrix/verification.rs's module doc for the flow.
        // Self-verification only: accountId always names *our own* Matrix
        // account, deviceId one of that same account's other logged-in
        // sessions.
        "listMatrixDevices" => match p_str_opt(params, "accountId") {
            None => (None, Some("listMatrixDevices requires \"accountId\"".to_string())),
            Some(account_id) => match backend::matrix::verification::list_own_devices(state, account_id).await {
                Ok(devices) => (Some(serde_json::json!(devices)), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
        },

        // Deleting (logging out) another session - unlike everything else
        // here, this is UIA-gated by the Matrix spec, so it needs the
        // account password, not just the accountId/deviceId pair the
        // other verification methods take.
        "deleteMatrixDevice" => {
            let (account_id, device_id, password) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "deviceId"), p_str_opt(params, "password")) {
                    (Some(a), Some(d), Some(p)) => (a, d, p),
                    _ => return (None, Some("deleteMatrixDevice requires \"accountId\", \"deviceId\" and \"password\"".to_string())),
                };
            match backend::matrix::verification::delete_device(state, account_id, device_id, password).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Where this account stands on cross-signing, and how to fix it.
        "matrixCrossSigningStatus" => match p_str_opt(params, "accountId") {
            None => (None, Some("matrixCrossSigningStatus requires \"accountId\"".to_string())),
            Some(account_id) => match backend::matrix::verification::cross_signing_status(state, account_id).await {
                Ok(status) => (Some(status), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
        },

        // Creating the identity where there is none. Never a reset: replacing
        // one un-verifies every device you have, everywhere, for everyone -
        // not something a client should offer behind the same button.
        "matrixBootstrapCrossSigning" => match p_str_opt(params, "accountId") {
            None => (None, Some("matrixBootstrapCrossSigning requires \"accountId\"".to_string())),
            Some(account_id) => {
                match backend::matrix::verification::bootstrap_cross_signing(state, account_id, p_str(params, "password", "")).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                }
            }
        },

        // Verifying another person, which is a different gesture from
        // verifying one of your own sessions: it travels through a direct
        // message with them, made if there is not one.
        "startMatrixUserVerification" => {
            let (account_id, user_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) {
                (Some(a), Some(u)) => (a, u),
                _ => return (None, Some("startMatrixUserVerification requires \"accountId\" and \"userId\"".to_string())),
            };
            match backend::matrix::verification::start_user_verification(state, account_id, user_id).await {
                Ok(verification_id) => (Some(serde_json::json!({ "verificationId": verification_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "startMatrixVerification" => {
            let (account_id, device_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "deviceId")) {
                (Some(a), Some(d)) => (a, d),
                _ => return (None, Some("startMatrixVerification requires \"accountId\" and \"deviceId\"".to_string())),
            };
            match backend::matrix::verification::start_verification(state, account_id, p_str_opt(params, "userId"), device_id).await {
                Ok(verification_id) => (Some(serde_json::json!({ "verificationId": verification_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The QR code for a verification in progress, drawn so another device
        // can scan it. None where one cannot be made, which is the ordinary
        // case without cross-signing - a code proves an identity the other
        // side can already check, and without one there is nothing to encode.
        "matrixVerificationQrCode" => {
            let (account_id, verification_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "verificationId")) {
                (Some(a), Some(v)) => (a, v),
                _ => return (None, Some("matrixVerificationQrCode requires \"accountId\" and \"verificationId\"".to_string())),
            };
            match backend::matrix::verification::qr_code(state, account_id, verification_id).await {
                Ok(svg) => (Some(serde_json::json!({ "svg": svg })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "respondMatrixVerification" => {
            let (account_id, verification_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "verificationId")) {
                (Some(a), Some(v)) => (a, v),
                _ => return (None, Some("respondMatrixVerification requires \"accountId\" and \"verificationId\"".to_string())),
            };
            let accept = p_bool(params, "accept", false);
            match backend::matrix::verification::respond_to_request(state, account_id, verification_id, accept).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "confirmMatrixVerification" => {
            let (account_id, verification_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "verificationId")) {
                (Some(a), Some(v)) => (a, v),
                _ => return (None, Some("confirmMatrixVerification requires \"accountId\" and \"verificationId\"".to_string())),
            };
            let matches = p_bool(params, "matches", false);
            match backend::matrix::verification::confirm_sas(state, account_id, verification_id, matches).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "cancelMatrixVerification" => {
            let (account_id, verification_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "verificationId")) {
                (Some(a), Some(v)) => (a, v),
                _ => return (None, Some("cancelMatrixVerification requires \"accountId\" and \"verificationId\"".to_string())),
            };
            match backend::matrix::verification::cancel(state, account_id, verification_id).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Recovery key (server-side room key backup) - see
        // backend/matrix/backup.rs's module doc. Both are synchronous:
        // the handful of real HTTP round trips involved aren't
        // long-running, unlike login - the potentially-slow part (backing
        // up a large existing history) already happens in the background
        // via the sync loop's own per-cycle run_pending_backup call.
        "setupMatrixRecoveryKey" => match p_str_opt(params, "accountId") {
            None => (None, Some("setupMatrixRecoveryKey requires \"accountId\"".to_string())),
            Some(account_id) => match backend::matrix::backup::setup_recovery_key(state, account_id).await {
                Ok(recovery_key) => (Some(serde_json::json!({ "recoveryKey": recovery_key })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
        },

        "restoreMatrixRecoveryKey" => {
            let (account_id, recovery_key) = match (p_str_opt(params, "accountId"), p_str_opt(params, "recoveryKey")) {
                (Some(a), Some(r)) => (a, r),
                _ => return (None, Some("restoreMatrixRecoveryKey requires \"accountId\" and \"recoveryKey\"".to_string())),
            };
            match backend::matrix::backup::restore_from_recovery_key(state, account_id, recovery_key).await {
                Ok(summary) => {
                    // Restoring a backup is the commonest moment for a
                    // roomful of "unable to decrypt" to become readable, and
                    // the one where somebody is watching to see whether it
                    // worked.
                    if let Some(session) = state.runtime.get_matrix_machine(account_id) {
                        backend::matrix::relock::retry_locked(state, &session, account_id).await;
                    }
                    (Some(serde_json::json!({ "restoredKeys": summary.imported_keys, "totalKeys": summary.total_keys })), None)
                }
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Room moderation - see backend/matrix/moderation.rs's module doc.
        // bufferId (not roomId) throughout, matching every other message-
        // scoped Matrix method - the buffer->room_id lookup happens inside
        // moderation.rs itself, same as sendMessage/editMessage/etc.
        // The GIFs a Telegram account can send: its saved ones, or what Telegram's GIF search finds; and sending one.
        "listTelegramGifs" | "sendTelegramGif" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"bufferId\"")));
            };
            if method == "listTelegramGifs" {
                return match backend::telegram::gifs::list(state, &buffer, p_str(params, "query", "")).await {
                    Ok(list) => (Some(list), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::telegram::gifs::send(state, &buffer, p_str(params, "id", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A t.me or tg:// link followed: the conversation it points into (joined if need be) and the message to go to.
        // Requires an explicit connected Telegram account (D19).
        "openTelegramLink" => {
            let Some(url) = p_str_opt(params, "url") else {
                return (None, Some("openTelegramLink requires \"url\"".to_string()));
            };
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("openTelegramLink requires \"accountId\"".to_string()));
            };
            match backend::telegram::links::open(state, account_id, url).await {
                Ok(opened) => (Some(backend::telegram::links::answer(&opened)), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The stickers a Telegram account can send, and sending one.
        "listTelegramStickers" | "sendTelegramSticker" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"bufferId\"")));
            };
            if method == "listTelegramStickers" {
                return match backend::telegram::stickers::list(state, &buffer).await {
                    Ok(list) => (Some(list), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::telegram::stickers::send(state, &buffer, p_str(params, "id", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "fluxerGuildFolders" => {
            let mut by_account = serde_json::Map::new();
            for handle in state.runtime.all_fluxer_handles() {
                let folders = handle.guild_folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
                by_account.insert(handle.account_id, serde_json::Value::Array(folders));
            }
            (Some(serde_json::Value::Object(by_account)), None)
        }

        // The folders each Discord account keeps its servers in (backend/discord/folders.rs), by account. The order of
        // the servers is their rail entries' `position`.
        "discordGuildFolders" => {
            let by_account: serde_json::Map<String, Value> = state
                .accounts
                .all_discord()
                .into_iter()
                .map(|c| c.account_id())
                .map(|id| { let folders = state.runtime.rail_folders(&id); (id, Value::Array(folders)) })
                .collect();
            (Some(Value::Object(by_account)), None)
        }

        // An account's chat folders, which the window shows as categories on the account's page, and the changes it
        // makes to them: see backend/telegram/folders.rs.
        "telegramFolders" => match p_str_opt(params, "accountId") {
            Some(account_id) if account_id.starts_with("telegram:") => (Some(backend::telegram::folders::current(account_id)), None),
            _ => (None, Some("telegramFolders requires a Telegram \"accountId\"".to_string())),
        },
        "createTelegramFolder" | "fileTelegramChat" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"bufferId\"")));
            };
            let done = if method == "createTelegramFolder" {
                backend::telegram::folders::create(state, &buffer, p_str(params, "name", "")).await
            } else {
                let to = params.get("folderId").and_then(|v| v.as_i64()).and_then(|n| i32::try_from(n).ok());
                backend::telegram::folders::file(state, &buffer, to).await
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }
        "renameTelegramFolder" | "deleteTelegramFolder" | "reorderTelegramFolders" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"accountId\"")));
            };
            let folder = params.get("folderId").and_then(|v| v.as_i64()).and_then(|n| i32::try_from(n).ok());
            let done = match (method, folder) {
                ("renameTelegramFolder", Some(id)) => backend::telegram::folders::rename(state, account_id, id, p_str(params, "name", "")).await,
                ("deleteTelegramFolder", Some(id)) => backend::telegram::folders::delete(state, account_id, id).await,
                ("reorderTelegramFolders", _) => {
                    let order: Vec<i32> = params.get("order").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|n| n.as_i64().and_then(|n| i32::try_from(n).ok())).collect()).unwrap_or_default();
                    backend::telegram::folders::reorder(state, account_id, &order).await
                }
                _ => Err(format!("{method} requires a \"folderId\"")),
            };
            match done {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Lets a Discord connection that is being held for having logged in too often through now.
        "connectDiscordAnyway" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("discord:")) else {
                return (None, Some("connectDiscordAnyway requires a Discord \"accountId\"".to_string()));
            };
            if backend::discord::identify_budget::connect_anyway(account_id) {
                (Some(ok_node()), None)
            } else {
                (None, Some("That account is not being held".to_string()))
            }
        }

        // Pressing a button under a bot's message; answers what the bot said back, for the window to show.
        "pressTelegramButton" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some("pressTelegramButton requires a Telegram \"bufferId\"".to_string()));
            };
            match backend::telegram::keyboards::press(state, &buffer, p_str(params, "messageId", ""), p_str(params, "customId", "")).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // The Telegram account itself: its profile, its @username, its picture, and the sessions signed in to it.
        "telegramOwnProfile" | "telegramSessions" | "setTelegramProfile" | "setTelegramUsername" | "setTelegramProfilePhoto" | "endTelegramSession" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"accountId\"")));
            };
            use backend::telegram::account as tg;
            let done: Result<serde_json::Value, String> = match method {
                "telegramOwnProfile" => tg::own_profile(state, account_id).await,
                "telegramSessions" => tg::sessions(state, account_id).await,
                "setTelegramProfile" => tg::set_profile(state, account_id, p_str_opt(params, "firstName"), p_str_opt(params, "lastName"), p_str_opt(params, "bio")).await.map(|()| ok_node()),
                "setTelegramUsername" => tg::set_username(state, account_id, p_str(params, "username", "")).await.map(|()| ok_node()),
                "setTelegramProfilePhoto" => tg::set_photo(state, account_id, p_str(params, "path", "")).await.map(|()| ok_node()),
                _ => tg::end_session(state, account_id, p_str(params, "sessionId", "")).await.map(|()| ok_node()),
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Making a Telegram group or channel, with the people named in it.
        "createTelegramChat" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("telegram:")) else {
                return (None, Some("createTelegramChat requires a Telegram \"accountId\"".to_string()));
            };
            let broadcast = p_str(params, "kind", "group") == "channel";
            match backend::telegram::chats::create(state, account_id, p_str(params, "title", ""), broadcast, p_str(params, "about", ""), p_str(params, "members", "")).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A Telegram group or channel's own settings, the people banned from it, and changing one setting.
        "telegramChatInfo" | "telegramBanned" | "telegramChatChange" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"bufferId\"")));
            };
            let done = match method {
                "telegramChatInfo" => backend::telegram::chats::info(state, &buffer).await,
                "telegramBanned" => backend::telegram::chats::banned(state, &buffer).await,
                _ => backend::telegram::chats::change(state, &buffer, p_str(params, "action", ""), params).await.map(|note| serde_json::json!({ "ok": true, "note": note })),
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Secret chats: asking somebody for one, the asks waiting, answering one, and a chat's timer and safety picture.
        "startTelegramSecretChat" | "telegramSecretRequests" | "answerTelegramSecretChat" => {
            let Some(account_id) = p_str_opt(params, "accountId").filter(|a| a.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"accountId\"")));
            };
            use backend::telegram::secret_flow as secret;
            let done = match method {
                "startTelegramSecretChat" => secret::start(state, account_id, p_str(params, "userId", "")).await.map(|b| serde_json::json!({ "bufferId": b })),
                "telegramSecretRequests" => secret::requests(state, account_id).await,
                _ => secret::answer(state, account_id, p_str(params, "chatId", ""), params.get("accept").and_then(|v| v.as_bool()).unwrap_or(false)).await.map(|b| serde_json::json!({ "bufferId": b })),
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }
        "telegramSecretInfo" | "setTelegramSecretTimer" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"bufferId\"")));
            };
            let done = if method == "telegramSecretInfo" {
                backend::telegram::secret_flow::info(state, &buffer).await
            } else {
                let seconds = params.get("seconds").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                backend::telegram::secret_flow::set_timer(state, &buffer, seconds).await.map(|()| ok_node())
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A call with one person on Telegram: placing it, picking up, hanging up, what the two apps say to connect the
        // media, and a rating. What each `op` takes, and the event of the same name, are in
        // backend/telegram/calls_flow.rs.
        "telegramCall" => {
            use backend::telegram::calls_flow as call;
            let op = p_str(params, "op", "");
            let done = if matches!(op, "info" | "start") {
                let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                    return (None, Some(format!("telegramCall \"{op}\" requires a Telegram \"bufferId\"")));
                };
                match op {
                    "info" => call::info(state, &buffer).await,
                    _ => call::start(state, &buffer, params.get("video").and_then(|v| v.as_bool()).unwrap_or(false)).await,
                }
            } else {
                let account_id = p_str(params, "accountId", "");
                if !account_id.starts_with("telegram:") {
                    return (None, Some(format!("telegramCall \"{op}\" requires a Telegram \"accountId\"")));
                }
                let id = p_str(params, "callId", "");
                match op {
                    "current" => Ok(call::current(account_id).await),
                    "answer" => call::answer(state, account_id, id).await,
                    "hangup" => call::hang_up(state, account_id, id, p_str(params, "reason", "") == "disconnect").await.map(|()| ok_node()),
                    "signal" => call::signal(account_id, id, params.get("message").unwrap_or(&Value::Null)).await.map(|()| ok_node()),
                    "connected" => call::connected(state, account_id, id).await.map(|()| ok_node()),
                    "rate" => call::rate(state, account_id, id, params.get("rating").and_then(|v| v.as_i64()).unwrap_or(0), p_str(params, "comment", "")).await.map(|()| ok_node()),
                    other => Err(format!("telegramCall has no \"{other}\"")),
                }
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // A group's or channel's voice chat: what it is like, starting it, joining with the window's offer, leaving,
        // muting, ending, who is in it, saying whether the camera is on (`video`: "stopped", "paused",
        // "screenPaused"), and sharing a screen (`present`, `stopPresenting`). See backend/telegram/voicechat.rs.
        "telegramVoice" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some("telegramVoice requires a Telegram \"bufferId\"".to_string()));
            };
            use backend::telegram::voicechat as voice;
            let call = p_str(params, "call", "");
            let flag = |k: &str| params.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
            let done = match p_str(params, "op", "") {
                "info" => voice::info(state, &buffer).await,
                "start" => voice::start(state, &buffer).await.map(|()| ok_node()),
                "join" => voice::join(state, &buffer, call, p_str(params, "params", ""), flag("muted")).await,
                "leave" => voice::leave(state, &buffer, call, params.get("source").and_then(|v| v.as_i64()).unwrap_or(0) as i32).await.map(|()| ok_node()),
                "mute" => voice::mute(state, &buffer, call, flag("muted"), p_str_opt(params, "userId")).await.map(|()| ok_node()),
                "end" => voice::end(state, &buffer, call).await.map(|()| ok_node()),
                "participants" => voice::participants(state, &buffer, call).await,
                "video" => {
                    let said = |k: &str| params.get(k).and_then(|v| v.as_bool());
                    voice::show(state, &buffer, call, said("stopped"), said("paused"), said("screenPaused")).await.map(|()| ok_node())
                }
                "present" => voice::present(state, &buffer, call, p_str(params, "params", "")).await,
                "stopPresenting" => voice::stop_presenting(state, &buffer, call).await.map(|()| ok_node()),
                other => Err(format!("telegramVoice has no \"{other}\"")),
            };
            match done {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // Reporting a message to Telegram's moderators, a step at a time: the reasons, then perhaps a comment.
        "reportTelegramMessage" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some("reportTelegramMessage requires a Telegram \"bufferId\"".to_string()));
            };
            match backend::telegram::people::report(state, &buffer, p_str(params, "messageId", ""), p_str(params, "option", ""), p_str(params, "comment", "")).await {
                Ok(answer) => (Some(answer), None),
                Err(e) => (None, Some(e)),
            }
        }

        // What this Telegram account may do to others in a conversation, and doing it.
        "telegramPermissions" | "moderateTelegramMember" => {
            let Some(buffer) = p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)).filter(|b| b.account_id.starts_with("telegram:")) else {
                return (None, Some(format!("{method} requires a Telegram \"bufferId\"")));
            };
            if method == "telegramPermissions" {
                return match backend::telegram::admin::permissions(state, &buffer).await {
                    Ok(permissions) => (Some(permissions), None),
                    Err(e) => (None, Some(e)),
                };
            }
            match backend::telegram::admin::moderate(state, &buffer, p_str(params, "userId", ""), p_str(params, "action", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(e)),
            }
        }

        "getMatrixRoomPermissions" => {
            let (account_id, buffer_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId")) {
                (Some(a), Some(b)) => (a, b),
                _ => return (None, Some("getMatrixRoomPermissions requires \"accountId\" and \"bufferId\"".to_string())),
            };
            match backend::matrix::moderation::permissions_for_buffer(state, account_id, buffer_id) {
                Ok(permissions) => (Some(permissions), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Invitations. Listed rather than turned into buffers: an invite is
        // not a room you are in, and answering it is a decision somebody has
        // to make. The set also arrives unprompted as a "matrixInvites"
        // event on every change, so this is for a client that has just
        // opened and missed the last one.
        "listMatrixInvites" => match p_str_opt(params, "accountId") {
            None => (None, Some("listMatrixInvites requires \"accountId\"".to_string())),
            Some(account_id) => (Some(serde_json::Value::Array(state.runtime.matrix_invites(account_id))), None),
        },

        // Accepting is an ordinary join, and declining is an ordinary leave;
        // the server drops the invitation either way and stops listing it,
        // which is how it disappears from the pending set on the next sync.
        "acceptMatrixInvite" | "declineMatrixInvite" => {
            let (account_id, room_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "roomId")) {
                (Some(a), Some(r)) => (a, r),
                _ => return (None, Some(format!("{method} requires \"accountId\" and \"roomId\""))),
            };
            let result = if method == "acceptMatrixInvite" {
                backend::matrix::accept_invite(state, account_id, room_id).await
            } else {
                backend::matrix::leave_room(state, account_id, room_id).await
            };
            match result {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What a space holds, including the rooms this account has not
        // joined - which sync cannot answer, because a room nobody here is
        // in appears in nobody's sync.
        "matrixSpaceHierarchy" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("matrixSpaceHierarchy requires \"accountId\"".to_string()));
            };
            // Named by room id, or by the buffer group a space owns - the
            // window has the latter and would otherwise have to keep a
            // second mapping of its own.
            let space_id = match p_str_opt(params, "spaceId") {
                Some(id) => id.to_string(),
                None => match p_str_opt(params, "groupId").and_then(backend::matrix::space_room_id) {
                    Some(id) => id,
                    None => return (None, Some("matrixSpaceHierarchy requires \"spaceId\" or \"groupId\"".to_string())),
                },
            };
            let from = p_str(params, "from", "");
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 100) as u32;
            match backend::matrix::space_hierarchy(state, account_id, &space_id, from, limit).await {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "joinMatrixRoom" => {
            let (account_id, room) = match (p_str_opt(params, "accountId"), p_str_opt(params, "roomIdOrAlias")) {
                (Some(a), Some(r)) => (a, r),
                _ => return (None, Some("joinMatrixRoom requires \"accountId\" and \"roomIdOrAlias\"".to_string())),
            };
            let via: Vec<String> = params
                .get("via")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            match backend::matrix::join_room(state, account_id, room, &via).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Starting an IRC conversation. Unlike every other protocol here
        // there is nothing to ask the server for - a query exists because a
        // client says it does - so this only creates the buffer and checks
        // whether the person is currently connected.
        // One way in for every service that has one-to-one conversations,
        // rather than a caller that has to know which method each of them
        // wants. What identifies somebody differs - IRC has only a nick,
        // Discord and Matrix have real ids - so both are taken and each
        // backend uses the one it can.
        //
        // The per-service methods below remain: they are what this dispatches
        // to, and they are still the right call where the caller already knows
        // which service it is talking about.
        "openDirectMessage" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("openDirectMessage requires \"accountId\"".to_string()));
            };
            let user_id = p_str_opt(params, "userId").unwrap_or("");
            let nick = p_str_opt(params, "nick").unwrap_or("");
            let Some(account) = state.runtime.list_accounts(state).into_iter().find(|a| a.id == account_id) else {
                return (None, Some(format!("no account {account_id}")));
            };

            let opened = match account.service.as_str() {
                // A query is local: IRC has no server-side notion of opening
                // one, so the nick is all there is and all that is needed.
                "irc" => {
                    let who = if nick.is_empty() { user_id } else { nick };
                    if who.is_empty() {
                        Err(anyhow::anyhow!("no nick to open a conversation with"))
                    } else {
                        backend::irc::open_query(state, account_id, who)
                    }
                }
                "discord" => {
                    if user_id.is_empty() {
                        Err(anyhow::anyhow!("Discord needs the person's id, not their name"))
                    } else {
                        backend::discord::open_dm(state, account_id, user_id).await
                    }
                }
                "matrix" => {
                    if user_id.is_empty() {
                        Err(anyhow::anyhow!("Matrix needs the person's id, not their name"))
                    } else {
                        backend::matrix::open_dm(state, account_id, user_id, nick).await
                    }
                }
                // A Twitch whisper is a conversation with a login: it exists as soon as it is named.
                "twitch" => {
                    let who = if nick.is_empty() { user_id } else { nick }.trim().trim_start_matches('@').to_lowercase();
                    if who.is_empty() || !who.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        Err(anyhow::anyhow!("no login to whisper to"))
                    } else {
                        Ok(state.runtime.ensure_buffer(state, account_id, &backend::twitch::chat::whisper_buffer(&who), "dm").id)
                    }
                }
                "stoat" => match (state.runtime.stoat_handle(account_id), user_id.is_empty()) {
                    (None, _) => Err(anyhow::anyhow!("that Stoat account is not connected")),
                    (_, true) => Err(anyhow::anyhow!("Stoat needs the person's id, not their name")),
                    (Some(handle), false) => backend::stoat::people::open_dm(state, &handle, user_id).await,
                },
                "signal" => match state.runtime.signal_handle(account_id) {
                    None => Err(anyhow::anyhow!("that Signal account is not connected")),
                    Some(handle) => backend::signal::inbox::open_dm(state, &handle, user_id).await,
                },
                "fluxer" => match (state.runtime.fluxer_handle(account_id), user_id.parse::<u64>().is_ok()) {
                    (None, _) => Err(anyhow::anyhow!("that Fluxer account is not connected")),
                    (_, false) => Err(anyhow::anyhow!("Fluxer needs the person's id, not their name")),
                    (Some(handle), true) => backend::fluxer::people::open_dm(state, &handle, user_id).await,
                },
                "telegram" => backend::telegram::people::open_dm(state, account_id, user_id).await.map_err(|e| anyhow::anyhow!(e)),
                "mattermost" => match state.runtime.mattermost_handle(account_id) {
                    None => Err(anyhow::anyhow!("that Mattermost account is not connected")),
                    Some(handle) => backend::mattermost::people::open_dm(state, &handle, if user_id.is_empty() { nick } else { user_id }).await,
                },
                "slack" => match state.runtime.slack_handle(account_id) {
                    None => Err(anyhow::anyhow!("that Slack account is not connected")),
                    Some(handle) => backend::slack::people::open_dm(state, &handle, if user_id.is_empty() { nick } else { user_id }).await,
                },
                other => Err(anyhow::anyhow!("{other} has no direct messages")),
            };
            match opened {
                Ok(buffer_id) => (Some(serde_json::json!({ "bufferId": buffer_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A private message on Sneedchat, which has no direct-message
        // conversations of its own: a whisper is addressed by name and shown
        // in the room, rather than opening anything.
        //
        // `bufferId` is where it was sent from, so it appears in that
        // conversation rather than in every room the account is in. Optional,
        // because a caller with no room in mind is answered rather than
        // refused - it simply goes everywhere instead.
        "sendWhisper" => {
            let (account_id, target, body) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "target"), p_str_opt(params, "body")) {
                    (Some(a), Some(t), Some(b)) => (a, t, b),
                    _ => return (None, Some("sendWhisper requires \"accountId\", \"target\" and \"body\"".to_string())),
                };
            let from_buffer = p_str_opt(params, "bufferId")
                .and_then(|id| state.runtime.get_buffer(id))
                .filter(|b| b.account_id == account_id)
                .map(|b| b.name);
            match backend::sneedchat::send_whisper(state, account_id, target, body, from_buffer.as_deref()).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "openMatrixDm" => {
            let (account_id, user_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) {
                (Some(a), Some(u)) => (a, u),
                _ => return (None, Some("openMatrixDm requires \"accountId\" and \"userId\"".to_string())),
            };
            let display_name = p_str_opt(params, "displayName").unwrap_or("");
            match backend::matrix::open_dm(state, account_id, user_id, display_name).await {
                Ok(buffer_id) => (Some(serde_json::json!({ "bufferId": buffer_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "kickMatrixMember" => {
            let (account_id, buffer_id, user_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId"), p_str_opt(params, "userId")) {
                    (Some(a), Some(b), Some(u)) => (a, b, u),
                    _ => return (None, Some("kickMatrixMember requires \"accountId\", \"bufferId\" and \"userId\"".to_string())),
                };
            let reason = p_str_opt(params, "reason");
            match backend::matrix::moderation::kick_member(state, account_id, buffer_id, user_id, reason).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Making a room, or a space - which is a room with a different
        // creation type and nothing else different, so it is one call.
        "createMatrixRoom" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("createMatrixRoom requires \"accountId\"".to_string()));
            };
            let name = p_str(params, "name", "").trim().to_string();
            if name.is_empty() {
                return (None, Some("a room needs a name".to_string()));
            }
            match backend::matrix::create_room(
                state,
                account_id,
                &name,
                p_str(params, "topic", ""),
                p_bool(params, "isSpace", false),
                p_bool(params, "isPublic", false),
                p_bool(params, "encrypted", false),
            )
            .await
            {
                Ok(room_id) => (Some(serde_json::json!({ "roomId": room_id })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A room's own name and topic. Two state events with one shape, which
        // is why they share a method rather than having one each.
        // What a room has hung on its wall: a jitsi, an etherpad, a
        // whiteboard, a dashboard somebody wrote.
        //
        // Answered with the url already filled in, because the caller has no
        // business knowing that a widget url carries $matrix_ variables - and
        // because filling them needs the account's own id, which is here and
        // not there.
        "listMatrixWidgets" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listMatrixWidgets requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if buffer.account_id.starts_with("xmpp:") {
                return match state.runtime.xmpp_handle(&buffer.account_id) {
                    Some(handle) => (Some(backend::xmpp::calls::muji::members(&handle, &buffer.id)), None),
                    None => (Some(serde_json::json!([])), None),
                };
            }
            let Some(room_id) = state.runtime.get_matrix_room(buffer_id) else {
                return (Some(serde_json::json!([])), None);
            };
            let user_id = state
                .accounts
                .get_matrix(&buffer.account_id)
                .map(|a| a.user_id)
                .unwrap_or_default();
            let filled: Vec<serde_json::Value> = state
                .runtime
                .matrix_widgets(&buffer.account_id, &room_id)
                .into_iter()
                .map(|mut widget| {
                    if let (Some(url), Some(id)) = (widget["url"].as_str(), widget["id"].as_str()) {
                        let opened = backend::matrix::widgets::fill(url, &user_id, &room_id, id);
                        widget["url"] = serde_json::json!(opened);
                    }
                    widget
                })
                .collect();
            (Some(serde_json::json!(filled)), None)
        }

        // Where a particular day is in a room. The server knows; a client
        // that had to find out by paging backwards would read a month of a
        // busy room to reach the start of it.
        "matrixEventAtDate" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("matrixEventAtDate requires \"bufferId\"".to_string()));
            };
            let Some(ts) = params.get("ts").and_then(|v| v.as_i64()) else {
                return (None, Some("matrixEventAtDate requires \"ts\" in seconds".to_string()));
            };
            let forwards = params.get("forwards").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::event_at(state, &buffer.account_id, buffer_id, ts * 1000, forwards).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Sharing a screen into a Discord call. The gateway is asked for a
        // stream; the connection it answers with is opened in the
        // background, and frames follow once it is up.
        "startDiscordScreenShare" | "stopDiscordScreenShare" => {
            // Where the stream goes: the voice channel the account is in,
            // named by the account - which is the only way to name a guild's
            // voice channel, since it is no conversation and has no buffer -
            // or, as before, a DM's conversation.
            let (account_id, guild_id, channel_id) = if let Some(buffer_id) = p_str_opt(params, "bufferId") {
                let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                    return (None, Some("no such buffer".to_string()));
                };
                let Some(channel_id) = state.runtime.get_discord_channel(buffer_id) else {
                    return (None, Some("that conversation has no channel".to_string()));
                };
                (buffer.account_id.clone(), state.runtime.get_discord_guild(buffer_id), channel_id)
            } else if let Some(account_id) = p_str_opt(params, "accountId") {
                let Some((guild_id, channel_id)) = state.voice.current_channel(account_id) else {
                    return (None, Some("not in a call".to_string()));
                };
                (account_id.to_string(), guild_id, channel_id)
            } else {
                return (None, Some(format!("{method} requires \"accountId\" or \"bufferId\"")));
            };
            let user_id = state.accounts.get_discord(&account_id).map(|a| a.user_id).unwrap_or_default();
            let key = backend::discord::golive::StreamKey {
                guild_id: guild_id.clone(),
                channel_id: channel_id.clone(),
                user_id,
            };
            let result = if method == "startDiscordScreenShare" {
                // The computer's sound goes with the picture unless the
                // window says otherwise.
                let sound = params.get("audio").and_then(|v| v.as_bool()).unwrap_or(true);
                backend::discord::golive::set_sound(&account_id, sound);
                // The size, rate and bitrate the window will encode at, so the
                // server tells viewers the truth. Clamped to what this
                // account's tier allows, which is what Discord itself enforces
                // in its own client.
                let limit = backend::discord::golive::stream_limit(state.runtime.discord_premium(&account_id));
                let default = backend::discord::voiceconn::VideoQuality::default();
                backend::discord::golive::set_quality(
                    &account_id,
                    backend::discord::voiceconn::VideoQuality {
                        width: p_i64(params, "width", default.width as i64).clamp(16, 3840) as u32,
                        height: (p_i64(params, "height", default.height as i64) as u32).clamp(16, limit.max_height),
                        framerate: (p_i64(params, "framerate", default.framerate as i64) as u32).clamp(1, limit.max_framerate),
                        bitrate: p_i64(params, "bitrate", default.bitrate as i64).clamp(100_000, 10_000_000) as u32,
                    },
                );
                backend::discord::golive::start(state, &account_id, guild_id.as_deref(), &channel_id)
            } else {
                backend::discord::golive::close(&account_id);
                backend::discord::golive::stop(state, &account_id, &key.to_wire())
            };
            match result {
                Ok(()) => (Some(serde_json::json!({ "streamKey": key.to_wire() })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Fetches a Go Live stream's preview thumbnail for hover cards in the
        // voice channel rail, without needing to join the channel first.
        "getDiscordStreamPreview" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("getDiscordStreamPreview requires \"accountId\"".to_string()));
            };
            let built = match (p_str_opt(params, "userId"), p_str_opt(params, "channelId")) {
                (Some(user_id), Some(channel_id)) => Some(
                    backend::discord::golive::StreamKey {
                        guild_id: p_str_opt(params, "guildId").map(str::to_string),
                        channel_id: channel_id.to_string(),
                        user_id: user_id.to_string(),
                    }
                    .to_wire(),
                ),
                _ => None,
            };
            let Some(stream_key) = p_str_opt(params, "streamKey").map(str::to_string).or(built) else {
                return (None, Some("getDiscordStreamPreview requires \"streamKey\", or \"userId\" and \"channelId\"".to_string()));
            };
            match backend::discord::golive::fetch_stream_preview(state, account_id, &stream_key).await {
                Ok(url) => (Some(serde_json::json!({ "url": url, "streamKey": stream_key })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Watching somebody else's stream, which is a different act from
        // hosting one: no capture, no encoder, and a connection that reads
        // rather than writes. The frames arrive as `discordStreamFrame`
        // events rather than as an answer here, because they keep coming.
        "watchDiscordStream" | "stopWatchingDiscordStream" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some(format!("{method} requires \"accountId\"")));
            };
            // The key, or the three things it is made of.
            //
            // Discord does not announce somebody else's stream to the people
            // who might watch it: STREAM_CREATE goes to the owner, and the
            // rest of the call learns only that a voice state has
            // `self_stream` set. So a viewer has to name the stream itself,
            // and the name is a function of where the stream is and whose it
            // is - both of which the roster already knows.
            let built = match (p_str_opt(params, "userId"), p_str_opt(params, "channelId")) {
                (Some(user_id), Some(channel_id)) => Some(
                    backend::discord::golive::StreamKey {
                        guild_id: p_str_opt(params, "guildId").map(str::to_string),
                        channel_id: channel_id.to_string(),
                        user_id: user_id.to_string(),
                    }
                    .to_wire(),
                ),
                _ => None,
            };
            let Some(stream_key) = p_str_opt(params, "streamKey").map(str::to_string).or(built) else {
                return (None, Some(format!("{method} requires \"streamKey\", or \"userId\" and \"channelId\"")));
            };
            let stream_key = stream_key.as_str();
            if method == "stopWatchingDiscordStream" {
                backend::discord::golive::stop_watching(account_id, stream_key);
                return (Some(ok_node()), None);
            }
            match backend::discord::golive::start_watching(state, account_id, stream_key) {
                // Answered with the key, because the caller may not have
                // known it: it is what every later event names the stream by.
                Ok(()) => (Some(serde_json::json!({ "streamKey": stream_key })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // One encoded frame, from the window that captured and encoded it.
        // Chromium has the encoders and this process has none, which is the
        // same division the Matrix calls draw from the other side.
        "sendDiscordVideoFrame" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("sendDiscordVideoFrame requires \"accountId\"".to_string()));
            };
            let Some(frame) = params.get("frame").and_then(|v| v.as_str()) else {
                return (None, Some("sendDiscordVideoFrame requires \"frame\"".to_string()));
            };
            let timestamp = params.get("timestampMicros").and_then(|v| v.as_i64()).unwrap_or(0);
            use base64::Engine;
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(frame) else {
                return (None, Some("that frame is not base64".to_string()));
            };
            // A camera goes on the voice connection, a screen on the stream's
            // own; the encoder in the window is the same for both.
            let sent = if p_str(params, "kind", "screen") == "camera" {
                backend::discord::voice::send_camera_frame(state, account_id, &bytes, timestamp).await
            } else {
                backend::discord::golive::send_frame(account_id, &bytes, timestamp).await
            };
            match sent {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // This end's camera in a Discord call, on or off. The picture itself
        // follows as `sendDiscordVideoFrame` with `kind: "camera"`.
        "setDiscordCamera" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("setDiscordCamera requires \"accountId\"".to_string()));
            };
            let on = p_bool(params, "on", false);
            let default = backend::discord::voiceconn::VideoQuality::default();
            let quality = backend::discord::voiceconn::VideoQuality {
                width: p_i64(params, "width", default.width as i64).clamp(16, 3840) as u32,
                height: p_i64(params, "height", default.height as i64).clamp(16, 2160) as u32,
                framerate: p_i64(params, "framerate", default.framerate as i64).clamp(1, 60) as u32,
                bitrate: p_i64(params, "bitrate", default.bitrate as i64).clamp(100_000, 10_000_000) as u32,
            };
            match backend::discord::voice::set_camera(state, account_id, on, quality) {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Whether a camera frame sent now would reach anybody - the group
        // has formed - so the window opens the camera only once it would.
        "discordCameraReady" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("discordCameraReady requires \"accountId\"".to_string()));
            };
            (Some(serde_json::json!({ "ready": backend::discord::voice::camera_ready(state, account_id) })), None)
        }

        // How good a stream this account may send. Discord ties it to the
        // account's tier, and its own client offers nothing above that.
        "discordStreamLimits" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("discordStreamLimits requires \"accountId\"".to_string()));
            };
            let limit = backend::discord::golive::stream_limit(state.runtime.discord_premium(account_id));
            (
                Some(serde_json::json!({ "maxHeight": limit.max_height, "maxFramerate": limit.max_framerate, "source": limit.source })),
                None,
            )
        }

        // Whether the stream connection is up and wants frames. The window
        // asks before it starts encoding, so a capture is not opened against
        // a connection that never arrived.
        "discordScreenShareReady" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("discordScreenShareReady requires \"accountId\"".to_string()));
            };
            let ready = backend::discord::golive::sending(account_id).await;
            (
                Some(serde_json::json!({
                    "ready": ready,
                    // Only once, and only when it is the answer: a stale
                    // reason shown beside a working stream would be worse
                    // than none.
                    "error": if ready { None } else { backend::discord::golive::take_last_error(account_id) },
                })),
                None,
            )
        }

        // The addresses that can reach this account - an email for password
        // recovery, a phone somebody gave the server years ago. Neither
        // could be seen, added or removed from here.
        "matrixThirdPartyIds" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("matrixThirdPartyIds requires \"accountId\"".to_string()));
            };
            match backend::matrix::account::third_party_ids(state, account_id).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Adding one is the two steps it really is: the homeserver mails a
        // link, and the account is only changed once somebody says they have
        // followed it. A single button would have to either lie about what
        // happened or block on an inbox.
        "matrixRequestEmailToken" => {
            let (account_id, address) = match (p_str_opt(params, "accountId"), p_str_opt(params, "address")) {
                (Some(a), Some(e)) => (a, e),
                _ => return (None, Some("matrixRequestEmailToken requires \"accountId\" and \"address\"".to_string())),
            };
            match backend::matrix::account::request_email_token(state, account_id, address).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "matrixAddThirdPartyId" => {
            let (account_id, sid, secret, password) = match (
                p_str_opt(params, "accountId"),
                p_str_opt(params, "sid"),
                p_str_opt(params, "clientSecret"),
                p_str_opt(params, "password"),
            ) {
                (Some(a), Some(s), Some(c), Some(p)) => (a, s, c, p),
                _ => {
                    return (
                        None,
                        Some("matrixAddThirdPartyId requires \"accountId\", \"sid\", \"clientSecret\" and \"password\"".to_string()),
                    )
                }
            };
            match backend::matrix::account::add_third_party_id(state, account_id, sid, secret, password).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "matrixRemoveThirdPartyId" => {
            let (account_id, medium, address) = match (
                p_str_opt(params, "accountId"),
                p_str_opt(params, "medium"),
                p_str_opt(params, "address"),
            ) {
                (Some(a), Some(m), Some(addr)) => (a, m, addr),
                _ => return (None, Some("matrixRemoveThirdPartyId requires \"accountId\", \"medium\" and \"address\"".to_string())),
            };
            match backend::matrix::account::remove_third_party_id(state, account_id, medium, address).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Closing the account for good. The homeserver is told first and this
        // machine is cleaned up afterwards, in that order: an account removed
        // here while the server still holds it would leave somebody with an
        // account they can no longer reach from the client that made it.
        // How an account can be closed - here with its password, or on its
        // provider's account page - asked before offering either.
        "matrixDeactivationRoute" => match p_str_opt(params, "accountId") {
            None => (None, Some("matrixDeactivationRoute requires \"accountId\"".to_string())),
            Some(id) => match backend::matrix::account::deactivation_route(state, id).await {
                Ok(route) => (Some(route), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
        },

        "deactivateMatrixAccount" => {
            let (account_id, password) = match (p_str_opt(params, "accountId"), p_str_opt(params, "password")) {
                (Some(a), Some(p)) => (a, p),
                _ => return (None, Some("deactivateMatrixAccount requires \"accountId\" and \"password\"".to_string())),
            };
            let erase = p_bool(params, "erase", false);
            if let Err(e) = backend::matrix::account::deactivate(state, account_id, password, erase).await {
                return (None, Some(format!("{e:#}")));
            }
            // The same cleanup removing an account does, because the account
            // is now gone in the strongest sense there is. Left behind, its
            // crypto store would be adopted by the next account added under
            // the same id - a device the homeserver has forgotten.
            state.runtime.disconnect(state, account_id);
            state.runtime.remove_buffers_for_account(state, account_id);
            state.runtime.clear_buffer_groups_for_account(account_id);
            state.highlights.forget(account_id);
            state.ignores.forget(account_id);
            state.notify_levels.forget_account(account_id);
            state.runtime.forget_account(account_id);
            if let Err(e) = state.store.forget_account(account_id) {
                tracing::warn!("could not clear the scrollback for {account_id}: {e}");
            }
            backend::matrix::crypto::forget(&crate::default_data_dir(), account_id);
            match state.accounts.remove(account_id) {
                Ok(_) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The emoji this account reached for last, kept on the account so it
        // follows the person between clients - the one part of a picker
        // worth carrying, because it is the part earned by use.
        "matrixRecentEmoji" | "matrixEmojiUsed" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some(format!("{method} requires \"accountId\"")));
            };
            let result = if method == "matrixRecentEmoji" {
                backend::matrix::recentemoji::list(state, account_id).await
            } else {
                let Some(emoji) = p_str_opt(params, "emoji") else {
                    return (None, Some("matrixEmojiUsed requires \"emoji\"".to_string()));
                };
                backend::matrix::recentemoji::record(state, account_id, emoji).await
            };
            match result {
                Ok(list) => (Some(serde_json::json!(list)), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Looking into a room before deciding to be in it. Joining is a
        // membership event everybody in the room can see, so without this
        // the decision to look and the decision to join were the same act.
        "matrixRoomSummary" => {
            let (account_id, room) = match (p_str_opt(params, "accountId"), p_str_opt(params, "room")) {
                (Some(a), Some(r)) => (a, r),
                _ => return (None, Some("matrixRoomSummary requires \"accountId\" and \"room\"".to_string())),
            };
            let via: Vec<String> = params
                .get("via")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            match backend::matrix::peek::summary(state, account_id, room, &via).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "matrixPeekRoom" => {
            let (account_id, room_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "roomId")) {
                (Some(a), Some(r)) => (a, r),
                _ => return (None, Some("matrixPeekRoom requires \"accountId\" and \"roomId\"".to_string())),
            };
            let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(20).min(100) as u32;
            match backend::matrix::peek::recent(state, account_id, room_id, limit).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What a room refuses and whose judgement it follows: its server
        // ACL, the policy rules it publishes, and the policy server it
        // defers to. Read on demand - all three are rare, and an ACL's whole
        // job is to explain an absence, which is a question somebody asks
        // rather than something they watch.
        "matrixRoomPolicy" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("matrixRoomPolicy requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::policy::room_policy(state, &buffer.account_id, buffer_id).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The deny list, one server at a time. The allow list is the
        // dangerous half and is not offered - see the module's own comment.
        "setMatrixServerDenied" => {
            let (buffer_id, server) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "server")) {
                (Some(b), Some(s)) => (b, s),
                _ => return (None, Some("setMatrixServerDenied requires \"bufferId\" and \"server\"".to_string())),
            };
            let denied = p_bool(params, "denied", true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::policy::set_denied(state, &buffer.account_id, buffer_id, server, denied).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // What version a room is on, and moving it to a newer one. An
        // upgrade makes a new room and tombstones the old one, so it is
        // offered as an action with its consequences written out rather than
        // as a setting.
        "matrixRoomVersion" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("matrixRoomVersion requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::roomsettings::room_version(state, &buffer.account_id, buffer_id).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "upgradeMatrixRoom" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("upgradeMatrixRoom requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            // The server's own default where none was named, which is what
            // "upgrade this room" means to somebody who has not chosen a
            // version - and the only answer that is right a year from now.
            let version = match p_str_opt(params, "version") {
                Some(v) => v.to_string(),
                None => state
                    .runtime
                    .matrix_server_facts(&buffer.account_id)
                    .and_then(|f| f.default_room_version)
                    .unwrap_or_default(),
            };
            if version.is_empty() {
                return (None, Some("this homeserver does not say which room version it makes".to_string()));
            }
            match backend::matrix::roomsettings::upgrade_room(state, &buffer.account_id, buffer_id, &version).await {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // A message's address, and what it actually says - the two things
        // somebody reaches for when reporting a problem in a room.
        "matrixMessageLink" | "matrixEventSource" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some(format!("{method} requires \"bufferId\" and \"messageId\""))),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let result = if method == "matrixMessageLink" {
                backend::matrix::permalinks::message_link(state, &buffer.account_id, buffer_id, message_id).await
            } else {
                backend::matrix::permalinks::event_source(state, &buffer.account_id, buffer_id, message_id).await
            };
            match result {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // How much of a room somebody who joins later can read. One of the
        // few room settings with a privacy consequence rather than a
        // cosmetic one, and read when it is looked at rather than cached -
        // it changes rarely and is asked about rarely, and a value fetched
        // as it is shown cannot be stale.
        "matrixHistoryVisibility" | "setMatrixHistoryVisibility" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some(format!("{method} requires \"bufferId\"")));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let result = if method == "matrixHistoryVisibility" {
                backend::matrix::roomsettings::history_visibility(state, &buffer.account_id, buffer_id).await
            } else {
                let Some(value) = p_str_opt(params, "value") else {
                    return (None, Some("setMatrixHistoryVisibility requires \"value\"".to_string()));
                };
                backend::matrix::roomsettings::set_history_visibility(state, &buffer.account_id, buffer_id, value)
                    .await
                    .map(|()| ok_node())
            };
            match result {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Who may come in. Read and written through one method the way
        // history visibility is, because the panel asks for both at the same
        // moment and for the same reason.
        "matrixJoinRule" | "setMatrixJoinRule" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some(format!("{method} requires \"bufferId\"")));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let result = if method == "matrixJoinRule" {
                backend::matrix::roomsettings::join_rule(state, &buffer.account_id, buffer_id).await
            } else {
                let Some(value) = p_str_opt(params, "value") else {
                    return (None, Some("setMatrixJoinRule requires \"value\"".to_string()));
                };
                // The spaces whose members may join, for the two rules that
                // take them. Absent everywhere else.
                //
                // Named by group id, the way setMatrixSpaceChild takes them -
                // that is what the rail and the room list hold, and a window
                // that had to keep room ids as well would be keeping two
                // names for one thing. A plain room id is taken too, for a
                // caller that has one.
                let allow: Vec<String> = params
                    .get("allow")
                    .and_then(Value::as_array)
                    .map(|list| {
                        list.iter()
                            .filter_map(|v| v.as_str())
                            .map(|id| crate::backend::matrix::space_room_id(id).unwrap_or_else(|| id.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                backend::matrix::roomsettings::set_join_rule(state, &buffer.account_id, buffer_id, value, &allow)
                    .await
                    .map(|()| ok_node())
            };
            match result {
                Ok(node) => (Some(node), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // How the account files a room: starred to the top, pushed to the
        // bottom, or neither. Per-room account data, so it travels - which is
        // the point, and why this is not the window's own pin.
        "setMatrixRoomTag" => {
            let (buffer_id, tag) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "tag")) {
                (Some(b), Some(t)) => (b, t),
                _ => return (None, Some("setMatrixRoomTag requires \"bufferId\" and \"tag\"".to_string())),
            };
            let on = params.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::tags::set(state, &buffer.account_id, buffer_id, tag, on).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The account's own stickers, from the packs it carries and the ones
        // its rooms share.
        "listMatrixStickers" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listMatrixStickers requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let account = match state.accounts.get_matrix(&buffer.account_id) {
                Some(a) => a,
                None => return (Some(serde_json::json!([])), None),
            };
            let mut out = Vec::new();
            for sticker in state.runtime.matrix_stickers(&buffer.account_id) {
                // Resolved here, where the token is: an mxc URI names media on
                // a homeserver and is not a URL anything can load.
                let path = backend::matrix::cached_media_path(&account.homeserver_url, &account.access_token, &sticker.mxc, "").await;
                out.push(serde_json::json!({
                    "name": sticker.name,
                    "pack": sticker.pack,
                    "mxc": sticker.mxc,
                    "body": sticker.body,
                    "url": path,
                }));
            }
            (Some(serde_json::json!(out)), None)
        }

        // A Discord account's stickers: every guild's, each marked with
        // whether it can go in this conversation.
        "listDiscordStickers" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listDiscordStickers requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if buffer.account_id.starts_with("fluxer:") {
                let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id) else {
                    return (Some(serde_json::json!([])), None);
                };
                return (Some(backend::fluxer::send::list_stickers(&handle, &buffer)), None);
            }
            let token = state.accounts.get_discord(&buffer.account_id).map(|c| c.token).unwrap_or_default();
            (Some(serde_json::json!(backend::discord::stickers::list(state, &buffer.account_id, buffer_id, &token).await)), None)
        }

        // A Lottie sticker's animation, fetched once and kept: the window
        // plays it from disk, because the CDN will not let a page read it.
        "discordStickerArt" => {
            let (account_id, sticker_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "stickerId")) {
                (Some(a), Some(s)) => (a, s),
                _ => return (None, Some("discordStickerArt requires \"accountId\" and \"stickerId\"".to_string())),
            };
            let token = state.accounts.get_discord(account_id).map(|c| c.token).unwrap_or_default();
            match backend::discord::stickers::lottie_file(&token, sticker_id).await {
                Ok(path) => (Some(serde_json::json!({ "path": path })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "sendDiscordSticker" => {
            let (buffer_id, sticker_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "stickerId")) {
                (Some(b), Some(s)) => (b, s),
                _ => return (None, Some("sendDiscordSticker requires \"bufferId\" and \"stickerId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if buffer.account_id.starts_with("fluxer:") {
                return match backend::fluxer::send::send_sticker(state, &buffer, sticker_id).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                };
            }
            let Some(cfg) = state.accounts.get_discord(&buffer.account_id) else {
                return (None, Some("account not connected".to_string()));
            };
            match backend::discord::stickers::send(state, buffer_id, &cfg.token, sticker_id).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "startFluxerThread" => {
            let (Some(buffer), Some(message_id)) = (p_str_opt(params, "bufferId").and_then(|b| state.runtime.get_buffer(b)), p_str_opt(params, "messageId")) else {
                return (None, Some("startFluxerThread requires \"bufferId\" and \"messageId\"".to_string()));
            };
            let Some(handle) = state.runtime.fluxer_handle(&buffer.account_id) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            let name = p_str(params, "name", "").trim();
            if name.is_empty() {
                return (None, Some("A thread needs a name".to_string()));
            }
            match backend::fluxer::threads::start_from(state, &handle, &buffer, message_id, name).await {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "setFluxerNote" => {
            let (Some(account_id), Some(user_id)) = (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) else {
                return (None, Some("setFluxerNote requires \"accountId\" and \"userId\"".to_string()));
            };
            let Some(handle) = state.runtime.fluxer_handle(account_id) else {
                return (None, Some("that Fluxer account is not connected".to_string()));
            };
            match backend::fluxer::profile::set_note(&handle, user_id, p_str(params, "note", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "sendMatrixSticker" => {
            let (buffer_id, mxc) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "mxc")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("sendMatrixSticker requires \"bufferId\" and \"mxc\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::send_sticker(state, &buffer.account_id, buffer_id, mxc, p_str(params, "body", "sticker")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Somewhere, as a pin. Live location sharing is a different feature
        // with different promises and is deliberately not this.
        "sendMatrixLocation" => {
            let (buffer_id, place) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "place")) {
                (Some(b), Some(p)) => (b, p),
                _ => return (None, Some("sendMatrixLocation requires \"bufferId\" and \"place\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::send_location(state, &buffer.account_id, buffer_id, place, p_str(params, "label", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Joining a room's call, or leaving it. The membership is state in
        // the room, so everybody else in it learns there is a call to join.
        "setMatrixCallMembership" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("setMatrixCallMembership requires \"bufferId\"".to_string()));
            };
            let joined = params.get("joined").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if joined {
                if let Some(why) = crate::net::route::router().call_refusal(&buffer.account_id) {
                    return (None, Some(why));
                }
            }
            // XMPP: the conversation's group call (XEP-0272), joined or left; see `backend/xmpp/calls/muji.rs`.
            if buffer.account_id.starts_with("xmpp:") {
                let Some(handle) = state.runtime.xmpp_handle(&buffer.account_id) else { return (None, Some("that XMPP account is not connected".to_string())) };
                if !joined {
                    backend::xmpp::calls::muji::leave(state, &handle, &buffer.id).await;
                    return (Some(ok_node()), None);
                }
                return match backend::xmpp::calls::muji::join(state, &handle, &buffer).await {
                    Ok(v) => (Some(v), None),
                    Err(e) => (None, Some(e)),
                };
            }
            let Some(account) = state.accounts.get_matrix(&buffer.account_id) else {
                return (None, Some("account not connected".to_string()));
            };
            let Some(room_id) = state.runtime.get_matrix_room(buffer_id) else {
                return (None, Some("that conversation is not a Matrix room".to_string()));
            };

            // Which kind of call this is. A media server where the call
            // already runs on one, or where this account has one to offer;
            // otherwise a mesh between the people in the room. Decided before
            // joining, because it decides what the membership says.
            let focus = if joined {
                backend::matrix::calls::find_focus(state, &buffer.account_id, &room_id).await
            } else {
                None
            };
            // And the way in, which is a token rather than a promise: asked
            // for here so that failing to get one fails the join rather than
            // leaving this account listed in a call it never reached.
            let media = match (&focus, joined) {
                (Some(focus), true) => {
                    match backend::matrix::calls::rtc_token(state, &buffer.account_id, &room_id, focus).await {
                        Ok(token) => Some(token),
                        Err(e) => return (None, Some(format!("{e:#}"))),
                    }
                }
                _ => None,
            };

            match backend::matrix::calls::set_membership(
                state,
                &buffer.account_id,
                buffer_id,
                &account.device_id,
                joined,
                focus.clone(),
            )
            .await
            {
                Ok(()) => (
                    Some(serde_json::json!({
                        "userId": account.user_id,
                        "deviceId": account.device_id,
                        // The room, which is what both ends of a call have in
                        // common: each account names the same room by its own
                        // buffer id, so a conference named after the buffer
                        // would be two conferences that never meet.
                        "roomId": room_id,
                        // Where the media goes. Absent means the mesh.
                        "media": media,
                        "encrypted": state.runtime.is_matrix_room_encrypted(buffer_id),
                    })),
                    None,
                ),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // This end's own media key, handed to the devices in the call.
        "sendMatrixCallKey" => {
            let (buffer_id, key) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "key")) {
                (Some(b), Some(k)) => (b, k),
                _ => return (None, Some("sendMatrixCallKey requires \"bufferId\" and \"key\"".to_string())),
            };
            let index = params.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::calls::send_key(state, &buffer.account_id, buffer_id, key, index).await {
                Ok(sent) => (Some(serde_json::json!({ "sentTo": sent })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Where this account's room calls go, for a homeserver that names no
        // media server of its own.
        // Keeping a dehydrated device, so room keys shared while this login
        // did not exist are not simply lost - see backend/matrix/dehydration.rs.
        //
        // Answers with a recovery code only where one had to be made, which is
        // the single moment it can be shown: it is not stored anywhere this
        // daemon can read it back.
        "enableMatrixDehydration" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("enableMatrixDehydration requires \"accountId\"".to_string()));
            };
            match backend::matrix::dehydration::enable(state, account_id, p_str_opt(params, "unlockWith")).await {
                Ok(code) => (Some(serde_json::json!({ "recoveryCode": code })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Sliding sync, per account and off by default - see
        // MatrixAccountConfig::prefer_sliding_sync for why it is a switch
        // rather than something taken automatically. Turning it either way
        // clears the stored token, so the next sync starts a fresh stream.
        "setMatrixSlidingSync" => match p_str_opt(params, "accountId") {
            None => (None, Some("setMatrixSlidingSync requires \"accountId\"".to_string())),
            Some(id) => {
                let on = params.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                account_mutation_result(state.accounts.set_matrix_prefer_sliding_sync(id, on))
            }
        },

        "setMatrixRtcFocus" => match p_str_opt(params, "accountId") {
            None => (None, Some("setMatrixRtcFocus requires \"accountId\"".to_string())),
            Some(id) => account_mutation_result(state.accounts.set_matrix_rtc_focus(id, p_str(params, "url", ""))),
        },

        "listMatrixCallMembers" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("listMatrixCallMembers requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            if buffer.account_id.starts_with("xmpp:") {
                return match state.runtime.xmpp_handle(&buffer.account_id) {
                    Some(handle) => (Some(backend::xmpp::calls::muji::members(&handle, &buffer.id)), None),
                    None => (Some(serde_json::json!([])), None),
                };
            }
            let Some(room_id) = state.runtime.get_matrix_room(buffer_id) else {
                return (Some(serde_json::json!([])), None);
            };
            let now = chrono::Utc::now().timestamp_millis();
            // Filtered on the way out as well as on the way in: a membership
            // read an hour ago may have expired since, and nobody refreshes
            // somebody else's.
            let live: Vec<serde_json::Value> = state
                .runtime
                .matrix_call_members(&buffer.account_id, &room_id)
                .into_iter()
                .filter(|m| m["membership"]["expires_ts"].as_i64().unwrap_or(0) > now)
                .collect();
            (Some(serde_json::json!(live)), None)
        }

        // Sending somebody else's message on, into another conversation.
        "forwardMessage" => {
            let (from_buffer, message_id, to_buffer) = match (
                p_str_opt(params, "fromBufferId"),
                p_str_opt(params, "messageId"),
                p_str_opt(params, "toBufferId"),
            ) {
                (Some(f), Some(m), Some(t)) => (f, m, t),
                _ => {
                    return (
                        None,
                        Some("forwardMessage requires \"fromBufferId\", \"messageId\" and \"toBufferId\"".to_string()),
                    )
                }
            };
            let (Some(source), Some(target)) = (state.runtime.get_buffer(from_buffer), state.runtime.get_buffer(to_buffer)) else {
                return (None, Some("no such conversation".to_string()));
            };
            // Forwarded the way each service forwards, or not at all. A quoted
            // copy posted as yours is not a forward, so nothing imitates one.
            //
            // Discord's is its own message type and does not leave the
            // account. Matrix's is the original content sent again - the same
            // upload, the same formatting - and an mxc resolves from any
            // homeserver, so it can go from one Matrix account to another.
            match (crate::model::service_of(&source.account_id), crate::model::service_of(&target.account_id)) {
                ("discord", "discord") if target.account_id == source.account_id => {
                    let Some(cfg) = state.accounts.get_discord(&source.account_id) else {
                        return (None, Some("account not connected".to_string()));
                    };
                    match backend::discord::forward_message(state, from_buffer, message_id, to_buffer, &cfg.token).await {
                        Ok(()) => (Some(ok_node()), None),
                        Err(e) => (None, Some(format!("{e:#}"))),
                    }
                }
                ("matrix", "matrix") => match backend::matrix::forward::forward_message(
                    state,
                    &source.account_id,
                    from_buffer,
                    message_id,
                    &target.account_id,
                    to_buffer,
                )
                .await
                {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                },
                ("slack", "slack") if target.account_id == source.account_id => match backend::slack::send::forward(state, &source, message_id, &target).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                ("telegram", "telegram") => match backend::telegram::people::forward(state, &source, message_id, &target).await {
                    Ok(()) => (Some(ok_node()), None),
                    Err(e) => (None, Some(e)),
                },
                _ => (
                    None,
                    Some("forwarding goes within one Discord, Slack or Telegram account, or between Matrix rooms".to_string()),
                ),
            }
        }

        // A form a bot asked for, filled in and sent back.
        "submitDiscordModal" => {
            let (buffer_id, custom_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "customId")) {
                (Some(b), Some(c)) => (b, c),
                _ => return (None, Some("submitDiscordModal requires \"bufferId\" and \"customId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let application_id = p_str(params, "applicationId", "");
            if application_id.is_empty() {
                return (None, Some("that form does not say which bot it belongs to".to_string()));
            }
            let values: Vec<(String, String)> = params
                .get("values")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|entry| {
                            Some((
                                entry["customId"].as_str()?.to_string(),
                                entry["value"].as_str().unwrap_or("").to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default();
            match backend::discord::submit_modal(
                state,
                &buffer.account_id,
                buffer_id,
                application_id,
                custom_id,
                p_str(params, "id", ""),
                &values,
            )
            .await
            {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Not hearing from somebody, on whichever service they are on.
        //
        // One method rather than one per backend, because the person doing it
        // is answering the same question everywhere - and the difference in
        // what it costs them is worth saying out loud, which is what the
        // answer carries back.
        "setIgnored" => {
            let (account_id, target) = match (p_str_opt(params, "accountId"), p_str_opt(params, "target")) {
                (Some(a), Some(t)) => (a, t),
                _ => return (None, Some("setIgnored requires \"accountId\" and \"target\"".to_string())),
            };
            let ignored = params.get("ignored").and_then(|v| v.as_bool()).unwrap_or(true);
            match apply_ignore(state, account_id, target, ignored).await {
                Ok(scope) => (Some(serde_json::json!({ "scope": scope })), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "listIgnored" => {
            let Some(account_id) = p_str_opt(params, "accountId") else {
                return (None, Some("listIgnored requires \"accountId\"".to_string()));
            };
            if crate::model::service_of(account_id) == "matrix" {
                // The homeserver's list, which the sync already keeps here.
                let mut users: Vec<String> = state.runtime.matrix_ignored(account_id).into_iter().collect();
                users.sort();
                return (Some(serde_json::json!(users)), None);
            }
            (Some(serde_json::json!(state.ignores.for_account(account_id))), None)
        }

        // Asking to be let into a room that is asked rather than entered.
        "knockMatrixRoom" => {
            let (account_id, room) = match (p_str_opt(params, "accountId"), p_str_opt(params, "roomIdOrAlias")) {
                (Some(a), Some(r)) => (a, r),
                _ => return (None, Some("knockMatrixRoom requires \"accountId\" and \"roomIdOrAlias\"".to_string())),
            };
            let via: Vec<String> = params
                .get("via")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            match backend::matrix::knock_room(state, account_id, room, &via, p_str(params, "reason", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Telling whoever runs the server about a message. Needs no power in
        // the room, which is the whole point of it.
        "reportMatrixMessage" => {
            let (buffer_id, message_id) = match (p_str_opt(params, "bufferId"), p_str_opt(params, "messageId")) {
                (Some(b), Some(m)) => (b, m),
                _ => return (None, Some("reportMatrixMessage requires \"bufferId\" and \"messageId\"".to_string())),
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::report_message(state, &buffer.account_id, buffer_id, message_id, p_str(params, "reason", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Telling whoever runs the server about a whole room, for when one
        // message out of it would understate what is wrong.
        "reportMatrixRoom" => {
            let Some(buffer_id) = p_str_opt(params, "bufferId") else {
                return (None, Some("reportMatrixRoom requires \"bufferId\"".to_string()));
            };
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            match backend::matrix::report_room(state, &buffer.account_id, buffer_id, p_str(params, "reason", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // The same about a person rather than a place. Takes an account
        // rather than a buffer: somebody being reported for what they do
        // across rooms is not reported from one of them.
        "reportMatrixUser" => {
            let (account_id, user_id) = match (p_str_opt(params, "accountId"), p_str_opt(params, "userId")) {
                (Some(a), Some(u)) => (a, u),
                _ => return (None, Some("reportMatrixUser requires \"accountId\" and \"userId\"".to_string())),
            };
            match backend::matrix::report_user(state, account_id, user_id, p_str(params, "reason", "")).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Putting a room in a space, or taking it out of one.
        "setMatrixSpaceChild" => {
            let (space_group_id, buffer_id) = match (p_str_opt(params, "spaceId"), p_str_opt(params, "bufferId")) {
                (Some(s), Some(b)) => (s, b),
                _ => return (None, Some("setMatrixSpaceChild requires \"spaceId\" and \"bufferId\"".to_string())),
            };
            let child = params.get("child").and_then(|v| v.as_bool()).unwrap_or(true);
            let Some(buffer) = state.runtime.get_buffer(buffer_id) else {
                return (None, Some("no such buffer".to_string()));
            };
            let Some(child_room) = state.runtime.get_matrix_room(buffer_id) else {
                return (None, Some("that conversation is not a Matrix room".to_string()));
            };
            // The client names the space by its group id, which is what the
            // rail and the room list both hold; the room id is inside it.
            let Some(space_room) = crate::backend::matrix::space_room_id(space_group_id) else {
                return (None, Some("that is not a Matrix space".to_string()));
            };
            match backend::matrix::set_space_child(state, &buffer.account_id, &space_room, &child_room, child).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Promoting or demoting somebody. Power levels were readable and
        // movable only downwards, through mute - so nobody could be made an
        // operator of a room from here.
        "setMatrixPowerLevel" => {
            let (account_id, buffer_id, user_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId"), p_str_opt(params, "userId")) {
                    (Some(a), Some(b), Some(u)) => (a, b, u),
                    _ => {
                        return (
                            None,
                            Some("setMatrixPowerLevel requires \"accountId\", \"bufferId\" and \"userId\"".to_string()),
                        )
                    }
                };
            let Some(level) = params.get("level").and_then(|v| v.as_i64()) else {
                return (None, Some("setMatrixPowerLevel requires a numeric \"level\"".to_string()));
            };
            match backend::matrix::moderation::set_power_level(state, account_id, buffer_id, user_id, level).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        // Asking somebody into a room. Its absence was the odd one out: this
        // client could accept an invitation and decline one, and never send
        // one - so a room created here could never gain a second member here.
        "inviteMatrixMember" => {
            let (account_id, buffer_id, user_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId"), p_str_opt(params, "userId")) {
                    (Some(a), Some(b), Some(u)) => (a, b, u),
                    _ => {
                        return (
                            None,
                            Some("inviteMatrixMember requires \"accountId\", \"bufferId\" and \"userId\"".to_string()),
                        )
                    }
                };
            // A Matrix id or nothing. The server would refuse anything else
            // anyway, but its error names an endpoint rather than the thing
            // that was typed.
            if !user_id.starts_with('@') || !user_id.contains(':') {
                return (None, Some(format!("\"{user_id}\" is not a Matrix address - they look like @someone:server")));
            }
            match backend::matrix::moderation::invite_member(state, account_id, buffer_id, user_id).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "banMatrixMember" => {
            let (account_id, buffer_id, user_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId"), p_str_opt(params, "userId")) {
                    (Some(a), Some(b), Some(u)) => (a, b, u),
                    _ => return (None, Some("banMatrixMember requires \"accountId\", \"bufferId\" and \"userId\"".to_string())),
                };
            let reason = p_str_opt(params, "reason");
            match backend::matrix::moderation::ban_member(state, account_id, buffer_id, user_id, reason).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "unbanMatrixMember" => {
            let (account_id, buffer_id, user_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId"), p_str_opt(params, "userId")) {
                    (Some(a), Some(b), Some(u)) => (a, b, u),
                    _ => return (None, Some("unbanMatrixMember requires \"accountId\", \"bufferId\" and \"userId\"".to_string())),
                };
            match backend::matrix::moderation::unban_member(state, account_id, buffer_id, user_id).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        "muteMatrixMember" => {
            let (account_id, buffer_id, user_id) =
                match (p_str_opt(params, "accountId"), p_str_opt(params, "bufferId"), p_str_opt(params, "userId")) {
                    (Some(a), Some(b), Some(u)) => (a, b, u),
                    _ => return (None, Some("muteMatrixMember requires \"accountId\", \"bufferId\" and \"userId\"".to_string())),
                };
            match backend::matrix::moderation::mute_member(state, account_id, buffer_id, user_id).await {
                Ok(()) => (Some(ok_node()), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            }
        }

        other => {
            if let Some(res) = backend::rocketchat::rpc::dispatch(state, other, params).await {
                return res;
            }
            if let Some(res) = backend::googlechat::rpc::dispatch(state, other, params).await {
                return res;
            }
            (None, Some(format!("unknown method \"{other}\"")))
        }
    }
}

/// Reads `params.rooms` as `[{"id": .., "name": ..}, ...]`. `None` when the
/// field is absent entirely (so callers can tell "not provided" from "an
/// explicit empty list") vs. malformed entries, which are just skipped.
fn parse_sneedchat_rooms(params: &Value) -> Option<Vec<crate::accounts::SneedChatRoom>> {
    let arr = params.get("rooms")?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|r| {
                let id = match r.get("id")? {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => return None,
                };
                let name = r.get("name")?.as_str()?.to_string();
                Some(crate::accounts::SneedChatRoom { id, name })
            })
            .collect(),
    )
}

/// The rail entry an account has by being an account.
///
/// Not stored anywhere: guilds and spaces are registered by the backends that
/// discover them, but an account's own entry is whatever the account says it
/// is right now - which is why renaming one has to say so itself.
fn account_group(account: &crate::model::Account) -> crate::model::BufferGroup {
    crate::model::BufferGroup {
        id: crate::model::account_group_id(&account.id),
        account_id: account.id.clone(),
        service: account.service.clone(),
        kind: "account".to_string(),
        name: account.display_name.clone(),
        icon_url: account.avatar_url.clone(),
        // After the guilds, which are the entries a user picks between most
        // often.
        position: 1000,
        pending: false,
    }
}

fn account_mutation_result(result: anyhow::Result<bool>) -> (Option<Value>, Option<String>) {
    match result {
        Ok(true) => (Some(ok_node()), None),
        Ok(false) => (None, Some("no such account".to_string())),
        Err(e) => (None, Some(format!("{e:#}"))),
    }
}

/// One person in a voice channel, as a frontend sees them.
///
/// The flags are what make a call view more than a list of names: whether
/// somebody is sharing a screen, has a camera on, or is silent. Discord sends
/// all four on the voice state and nowhere else, so this is the only place a
/// client can learn them.
fn voice_member_json(m: &crate::runtime::VoiceRosterEntry, own: &str) -> Value {
    serde_json::json!({
        "userId": m.user_id,
        "nick": m.name,
        "isSelf": m.user_id == own,
        // Absent rather than null when we have never seen their face, which
        // is what the frontend already falls back on for everyone else.
        "avatarUrl": m.avatar_url,
        "streaming": m.flags.streaming,
        "video": m.flags.video,
        "muted": m.flags.muted,
        "deafened": m.flags.deafened,
        // A stage's audience, and who among it has asked to speak.
        "suppressed": m.flags.suppressed,
        "handRaised": m.flags.hand_raised,
    })
}
