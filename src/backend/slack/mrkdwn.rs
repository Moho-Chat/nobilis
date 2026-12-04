//! Slack's `mrkdwn`, both ways.
//!
//! What Slack sends: `*bold*`, `_italic_`, `~strike~`, `` `code` ``, fenced blocks, `>` quotes, and its own `<...>`
//! tokens - `<https://x|label>` a link, `<@U123>` a person, `<#C123|name>` a channel, `<!here>` everybody here,
//! `<!subteam^S123>` a user group, `<!date^1392734382^{date_short}|fallback>` a date - with `&`, `<` and `>` in the
//! words escaped as `&amp;`, `&lt;` and `&gt;`. What the window draws is the Markdown Discord's is (`**bold**`, `*italic*`,
//! `~~strike~~`, `[label](url)`), so it is turned into that, people and channels by the names they have here.
//!
//! And back: what the composer writes is turned into mrkdwn, with `@somebody` and `#channel` made into Slack's tokens
//! where they name somebody or a channel the account knows, and the three characters escaped.

/// Who and what the tokens name, for drawing them.
pub trait Names {
    fn user(&self, id: &str) -> Option<String>;
    fn channel(&self, id: &str) -> Option<String>;
    fn group(&self, id: &str) -> Option<String>;
}

/// The reverse, for sending: an id by the name typed after `@` or `#`.
pub trait Ids {
    fn user_by_name(&self, name: &str) -> Option<String>;
    fn channel_by_name(&self, name: &str) -> Option<String>;
    fn group_by_handle(&self, handle: &str) -> Option<String>;
}

const STOW_OPEN: char = '\u{E000}';
const STOW_CLOSE: char = '\u{E001}';

/// Splits text into what is code (fenced or inline) and what is not, in order: `(is_code, text)`.
fn segments(text: &str) -> Vec<(bool, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let fence = rest.find("```");
        let tick = rest.find('`');
        match (fence, tick) {
            (Some(f), _) if Some(f) == tick => {
                let after = &rest[f + 3..];
                match after.find("```") {
                    Some(end) => {
                        if f > 0 {
                            out.push((false, rest[..f].to_string()));
                        }
                        out.push((true, rest[f..f + 3 + end + 3].to_string()));
                        rest = &after[end + 3..];
                    }
                    None => {
                        out.push((false, rest.to_string()));
                        break;
                    }
                }
            }
            (_, Some(t)) => {
                let after = &rest[t + 1..];
                match after.find(['`', '\n']) {
                    Some(end) if after.as_bytes()[end] == b'`' && end > 0 => {
                        if t > 0 {
                            out.push((false, rest[..t].to_string()));
                        }
                        out.push((true, rest[t..t + 1 + end + 1].to_string()));
                        rest = &after[end + 1..];
                    }
                    _ => {
                        out.push((false, rest[..t + 1].to_string()));
                        rest = after;
                    }
                }
            }
            _ => {
                out.push((false, rest.to_string()));
                break;
            }
        }
    }
    out
}

/// `&amp;`, `&lt;` and `&gt;` as the characters.
pub fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// The three characters Slack wants escaped in what is sent.
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric()
}

/// Turns `d...d` spans into `open...close`, where they are emphasis by Slack's rule: the delimiter not inside a word on
/// its outer side, not beside a space on its inner side, and closed on the same line.
fn emphasis(text: &str, d: char, open: &str, close: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let opens = c == d && (i == 0 || !is_word(chars[i - 1]) && chars[i - 1] != d) && chars.get(i + 1).is_some_and(|n| !n.is_whitespace() && *n != d);
        if opens {
            // The closing delimiter: not after a space, not before a word character, on this line.
            let mut j = i + 2;
            let mut found = None;
            while j < chars.len() && chars[j] != '\n' {
                if chars[j] == d && !chars[j - 1].is_whitespace() && chars.get(j + 1).is_none_or(|n| !is_word(*n) && *n != d) {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(j) = found {
                out.push_str(open);
                out.extend(&chars[i + 1..j]);
                out.push_str(close);
                i = j + 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// A `<!date^...>` token's words: its fallback, or the date itself where there is none.
fn date_words(inner: &str) -> String {
    let (spec, fallback) = inner.split_once('|').unwrap_or((inner, ""));
    if !fallback.is_empty() {
        return fallback.to_string();
    }
    let ts = spec.split('^').nth(1).and_then(|t| t.parse::<i64>().ok()).unwrap_or(0);
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_else(|| "a date".to_string())
}

/// One `<...>` token as the window's Markdown.
fn token(inner: &str, names: &dyn Names) -> String {
    let (target, label) = match inner.split_once('|') {
        Some((t, l)) => (t, Some(l)),
        None => (inner, None),
    };
    if let Some(id) = target.strip_prefix('@') {
        let name = names.user(id).or(label.map(str::to_string)).unwrap_or_else(|| id.to_string());
        return format!("@{name}");
    }
    if let Some(id) = target.strip_prefix('#') {
        let name = names.channel(id).or(label.map(str::to_string)).unwrap_or_else(|| id.to_string());
        return format!("#{name}");
    }
    if let Some(special) = target.strip_prefix('!') {
        if let Some(rest) = special.strip_prefix("subteam^") {
            let handle = names.group(rest).or(label.map(|l| l.trim_start_matches('@').to_string())).unwrap_or_else(|| rest.to_string());
            return format!("@{handle}");
        }
        if special.starts_with("date^") {
            return date_words(inner.trim_start_matches('!'));
        }
        return match special {
            "here" | "here|here" | "here|@here" => "@here".to_string(),
            "channel" | "channel|channel" | "channel|@channel" => "@channel".to_string(),
            "everyone" | "everyone|everyone" | "everyone|@everyone" => "@everyone".to_string(),
            _ => label.map(str::to_string).unwrap_or_else(|| format!("@{}", special.split('|').next().unwrap_or(special))),
        };
    }
    let url = unescape(target);
    let shown = label.map(unescape);
    if let Some(addr) = url.strip_prefix("mailto:") {
        return shown.unwrap_or_else(|| addr.to_string());
    }
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return shown.unwrap_or(url);
    }
    match shown {
        Some(l) if l != url && !l.is_empty() => format!("[{}]({url})", l.replace(['[', ']'], "")),
        _ => url,
    }
}

/// Slack's mrkdwn as the window's Markdown.
pub fn to_markdown(text: &str, names: &dyn Names) -> String {
    let mut out = String::with_capacity(text.len());
    for (code, part) in segments(text) {
        if code {
            out.push_str(&unescape(&part));
            continue;
        }
        // The tokens first, put aside so nothing in an address (an underscore, an asterisk) is read as emphasis.
        let mut stash: Vec<String> = Vec::new();
        let mut held = String::with_capacity(part.len());
        let mut rest = part.as_str();
        while let Some(at) = rest.find('<') {
            held.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            match after.find('>') {
                Some(end) if !after[..end].contains('\n') && end > 0 => {
                    stash.push(token(&after[..end], names));
                    held.push(STOW_OPEN);
                    held.push_str(&(stash.len() - 1).to_string());
                    held.push(STOW_CLOSE);
                    rest = &after[end + 1..];
                }
                _ => {
                    held.push('<');
                    rest = after;
                }
            }
        }
        held.push_str(rest);
        let held = emphasis(&held, '*', "**", "**");
        let held = emphasis(&held, '~', "~~", "~~");
        // `_italic_` as `*italic*`: the window takes an underscore only between spaces, and Slack's ends at punctuation.
        let held = emphasis(&held, '_', "*", "*");
        let mut it = held.split(STOW_OPEN);
        out.push_str(&unescape(it.next().unwrap_or("")));
        for piece in it {
            match piece.split_once(STOW_CLOSE) {
                Some((n, tail)) => {
                    out.push_str(n.parse::<usize>().ok().and_then(|i| stash.get(i)).map(String::as_str).unwrap_or(""));
                    out.push_str(&unescape(tail));
                }
                None => out.push_str(&unescape(piece)),
            }
        }
    }
    out
}

/// The window's Markdown as Slack's mrkdwn, with people, groups and channels named as Slack's tokens.
pub fn from_markdown(text: &str, ids: &dyn Ids) -> String {
    let mut out = String::with_capacity(text.len());
    for (code, part) in segments(text) {
        if code {
            out.push_str(&escape(&part));
            continue;
        }
        // Links, put aside before anything is escaped.
        let mut stash: Vec<String> = Vec::new();
        let mut held = String::new();
        let mut rest = part.as_str();
        while let Some(at) = rest.find('[') {
            held.push_str(&rest[..at]);
            let after = &rest[at..];
            let parsed = after.find("](").and_then(|mid| {
                let label = &after[1..mid];
                let tail = &after[mid + 2..];
                let end = tail.find(')')?;
                let url = &tail[..end];
                (!label.contains('\n') && (url.starts_with("http://") || url.starts_with("https://")) && !url.contains(' ')).then(|| (label.to_string(), url.to_string(), mid + 2 + end + 1))
            });
            match parsed {
                Some((label, url, used)) => {
                    stash.push(format!("<{}|{}>", url.replace('|', "%7C"), escape(&label)));
                    held.push(STOW_OPEN);
                    held.push_str(&(stash.len() - 1).to_string());
                    held.push(STOW_CLOSE);
                    rest = &after[used..];
                }
                None => {
                    held.push('[');
                    rest = &after[1..];
                }
            }
        }
        held.push_str(rest);
        let mut held = escape(&held);
        // Bold, then italic, then strike: `**b**` is Slack's `*b*`, and a single `*i*` its `_i_`.
        held = emphasis(&held, '*', "\u{E002}", "\u{E002}");
        held = held.replace("**", "\u{E003}");
        held = held.replace('\u{E002}', "_");
        held = held.replace('\u{E003}', "*");
        held = held.replace("~~", "~");
        held = mentions(&held, ids);
        let mut restored = String::new();
        let mut it = held.split(STOW_OPEN);
        restored.push_str(it.next().unwrap_or(""));
        for piece in it {
            match piece.split_once(STOW_CLOSE) {
                Some((n, tail)) => {
                    restored.push_str(n.parse::<usize>().ok().and_then(|i| stash.get(i)).map(String::as_str).unwrap_or(""));
                    restored.push_str(tail);
                }
                None => restored.push_str(piece),
            }
        }
        out.push_str(&restored);
    }
    out
}

/// `@name` and `#channel` as Slack's tokens, where they name somebody, a group or a channel the account knows.
fn mentions(text: &str, ids: &dyn Ids) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let starts = (c == '@' || c == '#') && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '/' || chars[i - 1] == '&'));
        if starts {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || matches!(chars[j], '_' | '-' | '.')) {
                j += 1;
            }
            // A name does not end in a full stop: that is the sentence's.
            while j > i + 1 && chars[j - 1] == '.' {
                j -= 1;
            }
            let name: String = chars[i + 1..j].iter().collect();
            if !name.is_empty() {
                let made = if c == '@' {
                    match name.as_str() {
                        "here" => Some("<!here>".to_string()),
                        "channel" => Some("<!channel>".to_string()),
                        "everyone" => Some("<!everyone>".to_string()),
                        _ => ids.user_by_name(&name).map(|id| format!("<@{id}>")).or_else(|| ids.group_by_handle(&name).map(|id| format!("<!subteam^{id}>"))),
                    }
                } else {
                    ids.channel_by_name(&name).map(|id| format!("<#{id}>"))
                };
                if let Some(made) = made {
                    out.push_str(&made);
                    i = j;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Known;
    impl Names for Known {
        fn user(&self, id: &str) -> Option<String> {
            (id == "U1").then(|| "Ann Lee".to_string())
        }
        fn channel(&self, id: &str) -> Option<String> {
            (id == "C1").then(|| "general".to_string())
        }
        fn group(&self, id: &str) -> Option<String> {
            (id == "S1").then(|| "designers".to_string())
        }
    }
    impl Ids for Known {
        fn user_by_name(&self, name: &str) -> Option<String> {
            (name == "ann").then(|| "U1".to_string())
        }
        fn channel_by_name(&self, name: &str) -> Option<String> {
            (name == "general").then(|| "C1".to_string())
        }
        fn group_by_handle(&self, handle: &str) -> Option<String> {
            (handle == "designers").then(|| "S1".to_string())
        }
    }

    #[test]
    fn emphasis_is_drawn_as_the_windows_markdown() {
        assert_eq!(to_markdown("*bold* and _italic_ and ~gone~", &Known), "**bold** and *italic* and ~~gone~~");
        assert_eq!(to_markdown("_two_, then snake_case_name", &Known), "*two*, then snake_case_name");
        assert_eq!(to_markdown("2*3*4 is not bold, nor is * this *", &Known), "2*3*4 is not bold, nor is * this *");
        assert_eq!(to_markdown("`*code*` and ```\n*block*\n```", &Known), "`*code*` and ```\n*block*\n```");
    }

    #[test]
    fn tokens_are_drawn_as_names_and_links() {
        assert_eq!(to_markdown("hi <@U1>, see <#C1> and <#C9|random>", &Known), "hi @Ann Lee, see #general and #random");
        assert_eq!(to_markdown("<!here> <!channel> <!subteam^S1> <!subteam^S2|@ops>", &Known), "@here @channel @designers @ops");
        assert_eq!(to_markdown("<https://example.org/a_b_c|the site> and <https://x.org/a_b>", &Known), "[the site](https://example.org/a_b_c) and https://x.org/a_b");
        assert_eq!(to_markdown("<mailto:a@b.org|a@b.org>", &Known), "a@b.org");
        assert_eq!(to_markdown("<!date^1392734382^{date_short}|Feb 18, 2014>", &Known), "Feb 18, 2014");
    }

    #[test]
    fn escaped_characters_are_the_characters() {
        assert_eq!(to_markdown("a &lt; b &amp;&amp; c &gt; d", &Known), "a < b && c > d");
        assert_eq!(to_markdown("&gt; quoted\n<@U1> said &amp;", &Known), "> quoted\n@Ann Lee said &");
        assert_eq!(to_markdown("`a &lt; b`", &Known), "`a < b`");
    }

    #[test]
    fn what_is_typed_goes_out_as_mrkdwn() {
        assert_eq!(from_markdown("**bold** and *italic* and ~~gone~~", &Known), "*bold* and _italic_ and ~gone~");
        assert_eq!(from_markdown("_italic_ stays", &Known), "_italic_ stays");
        assert_eq!(from_markdown("[the site](https://example.org/a_b) here", &Known), "<https://example.org/a_b|the site> here");
        assert_eq!(from_markdown("a < b & c > d", &Known), "a &lt; b &amp; c &gt; d");
        assert_eq!(from_markdown("`**not bold** <x>`", &Known), "`**not bold** &lt;x&gt;`");
    }

    #[test]
    fn names_typed_become_slacks_tokens() {
        assert_eq!(from_markdown("hi @ann, see #general.", &Known), "hi <@U1>, see <#C1>.");
        assert_eq!(from_markdown("@here @channel @designers @nobody", &Known), "<!here> <!channel> <!subteam^S1> @nobody");
        assert_eq!(from_markdown("mail ann@ann.org", &Known), "mail ann@ann.org", "an address is not a mention");
    }
}
