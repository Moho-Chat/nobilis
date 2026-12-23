//! The parts of the end-to-end TL that only look like Telegram's ordinary one.
//!
//! What travels inside a secret chat is a schema of its own, with its own layers. Its documents' attributes, its
//! formatting and its stickers have the same names as the API's, but the older constructors: an API type written
//! there could not be read by an official app, and theirs read as the API's would be refused, or misread from there
//! on. So they are written and read here, and turned into the API's types, which the rest of moho draws.
//!
//! Every constructor below is from Telegram's own `secret_api.tl`
//! (github.com/tdlib/td, td/generate/scheme/secret_api.tl) and core.telegram.org/schema/end-to-end.

use anyhow::Result;
use grammers_client::tl;
use grammers_client::tl::{Cursor, Deserializable, Serializable};
use tl::enums::{DocumentAttribute as A, MessageEntity as E};

const VECTOR: u32 = 0x1cb5c415;

const ATTR_IMAGE_SIZE: u32 = 0x6c37c15c;
const ATTR_ANIMATED: u32 = 0x11b58939;
const ATTR_STICKER_23: u32 = 0xfb0a5727;
const ATTR_STICKER: u32 = 0x3a556302;
const ATTR_VIDEO_23: u32 = 0x5910cccb;
const ATTR_VIDEO: u32 = 0x0ef02ce6;
const ATTR_AUDIO_23: u32 = 0x051448e5;
const ATTR_AUDIO_45: u32 = 0xded218e0;
const ATTR_AUDIO: u32 = 0x9852f9c6;
const ATTR_FILENAME: u32 = 0x15590068;
const STICKERS_SHORT_NAME: u32 = 0x861cc8a0;
const STICKERS_EMPTY: u32 = 0xffb62b95;

const SIZE_EMPTY: u32 = 0x0e17e23c;
const SIZE: u32 = 0x77bfb61b;
const SIZE_CACHED: u32 = 0xe9a734fa;
const LOCATION_UNAVAILABLE: u32 = 0x7c596b46;
const LOCATION: u32 = 0x53d69076;

const E_UNKNOWN: u32 = 0xbb92ba95;
const E_MENTION: u32 = 0xfa04579d;
const E_HASHTAG: u32 = 0x6f635b0d;
const E_BOT_COMMAND: u32 = 0x6cef8ac7;
const E_URL: u32 = 0x6ed02538;
const E_EMAIL: u32 = 0x64e475c2;
const E_BOLD: u32 = 0xbd610bc9;
const E_ITALIC: u32 = 0x826f8b60;
const E_CODE: u32 = 0x28a20571;
const E_PRE: u32 = 0x73924be0;
const E_TEXT_URL: u32 = 0x76a6d327;
const E_MENTION_NAME: u32 = 0x352dca58;
const E_PHONE: u32 = 0x9b69e34b;
const E_CASHTAG: u32 = 0x4c4e743f;
const E_BANK_CARD: u32 = 0x761e6af4;
const E_UNDERLINE: u32 = 0x9c4e7e8b;
const E_STRIKE: u32 = 0xbf0693d4;
const E_BLOCKQUOTE: u32 = 0x020df5d0;
const E_SPOILER: u32 = 0x32ca960f;
const E_CUSTOM_EMOJI: u32 = 0xc8cf05f8;

/// The layer that brought underline, strike-through and quotes, and the one that brought spoilers.
const LAYER_UNDERLINE: i32 = 101;
const LAYER_SPOILER: i32 = 144;

pub(super) fn put<T: Serializable>(out: &mut Vec<u8>, v: T) {
    v.serialize(out);
}

pub(super) fn get<T: Deserializable>(c: &mut Cursor) -> Result<T> {
    T::deserialize(c).map_err(|e| anyhow::anyhow!("{e}"))
}

fn list<T>(c: &mut Cursor, mut one: impl FnMut(&mut Cursor) -> Result<T>) -> Result<Vec<T>> {
    let id: u32 = get(c)?;
    anyhow::ensure!(id == VECTOR, "a list was expected, not {id:08x}");
    let n: i32 = get(c)?;
    // The number is the other side's word: what is really there ends the reading, not a reservation of that size.
    let mut out = Vec::new();
    for _ in 0..n.max(0) {
        out.push(one(c)?);
    }
    Ok(out)
}

fn write_list(out: &mut Vec<u8>, items: Vec<Vec<u8>>) {
    put(out, VECTOR);
    put(out, items.len() as i32);
    for item in items {
        out.extend(item);
    }
}

/// A document's attributes, as the end-to-end schema has them. One it has no word for is left out.
pub(super) fn write_attributes(out: &mut Vec<u8>, attributes: &[A]) {
    let items = attributes.iter().filter_map(|a| {
        let mut o = Vec::new();
        match a {
            A::ImageSize(s) => {
                put(&mut o, ATTR_IMAGE_SIZE);
                put(&mut o, s.w);
                put(&mut o, s.h);
            }
            A::Animated => put(&mut o, ATTR_ANIMATED),
            A::Video(v) => {
                put(&mut o, ATTR_VIDEO);
                put(&mut o, u32::from(v.round_message));
                put(&mut o, v.duration.round() as i32);
                put(&mut o, v.w);
                put(&mut o, v.h);
            }
            A::Audio(a) => {
                put(&mut o, ATTR_AUDIO);
                let flags = (u32::from(a.voice) << 10) | u32::from(a.title.is_some()) | (u32::from(a.performer.is_some()) << 1) | (u32::from(a.waveform.is_some()) << 2);
                put(&mut o, flags);
                put(&mut o, a.duration);
                if let Some(t) = &a.title {
                    put(&mut o, t.clone());
                }
                if let Some(p) = &a.performer {
                    put(&mut o, p.clone());
                }
                if let Some(w) = &a.waveform {
                    put(&mut o, w.clone());
                }
            }
            A::Filename(f) => {
                put(&mut o, ATTR_FILENAME);
                put(&mut o, f.file_name.clone());
            }
            _ => return None,
        }
        Some(o)
    });
    write_list(out, items.collect());
}

fn sticker(alt: String, stickerset: tl::enums::InputStickerSet) -> A {
    A::Sticker(tl::types::DocumentAttributeSticker { mask: false, alt, stickerset, mask_coords: None })
}

fn audio(voice: bool, duration: i32, title: Option<String>, performer: Option<String>, waveform: Option<Vec<u8>>) -> A {
    A::Audio(tl::types::DocumentAttributeAudio { voice, duration, title, performer, waveform })
}

fn video(round_message: bool, duration: i32, w: i32, h: i32) -> A {
    A::Video(tl::types::DocumentAttributeVideo { round_message, supports_streaming: false, nosound: false, duration: f64::from(duration), w, h, preload_prefix_size: None, video_start_ts: None, video_codec: None })
}

fn read_attribute(c: &mut Cursor) -> Result<A> {
    let id: u32 = get(c)?;
    Ok(match id {
        ATTR_IMAGE_SIZE => A::ImageSize(tl::types::DocumentAttributeImageSize { w: get(c)?, h: get(c)? }),
        ATTR_ANIMATED => A::Animated,
        ATTR_STICKER_23 => sticker(String::new(), tl::enums::InputStickerSet::Empty),
        ATTR_STICKER => {
            let alt = get(c)?;
            let set: u32 = get(c)?;
            let set = match set {
                STICKERS_SHORT_NAME => tl::types::InputStickerSetShortName { short_name: get(c)? }.into(),
                STICKERS_EMPTY => tl::enums::InputStickerSet::Empty,
                other => anyhow::bail!("a sticker set of a kind moho does not know ({other:08x})"),
            };
            sticker(alt, set)
        }
        ATTR_VIDEO_23 => video(false, get(c)?, get(c)?, get(c)?),
        ATTR_VIDEO => {
            let flags: u32 = get(c)?;
            video(flags & 1 != 0, get(c)?, get(c)?, get(c)?)
        }
        ATTR_AUDIO_23 => audio(false, get(c)?, None, None, None),
        ATTR_AUDIO_45 => audio(false, get(c)?, Some(get(c)?), Some(get(c)?), None),
        ATTR_AUDIO => {
            let flags: u32 = get(c)?;
            let duration = get(c)?;
            let title = if flags & 1 != 0 { Some(get(c)?) } else { None };
            let performer = if flags & 2 != 0 { Some(get(c)?) } else { None };
            let waveform = if flags & 4 != 0 { Some(get(c)?) } else { None };
            audio(flags & (1 << 10) != 0, duration, title, performer, waveform)
        }
        ATTR_FILENAME => A::Filename(tl::types::DocumentAttributeFilename { file_name: get(c)? }),
        other => anyhow::bail!("an attribute of a kind moho does not know ({other:08x})"),
    })
}

pub(super) fn read_attributes(c: &mut Cursor) -> Result<Vec<A>> {
    list(c, read_attribute)
}

/// Reads past the small picture of a sticker sent by reference: moho draws none, but what follows it is wanted.
pub(super) fn skip_photo_size(c: &mut Cursor) -> Result<()> {
    let id: u32 = get(c)?;
    let _kind: String = get(c)?;
    if id == SIZE_EMPTY {
        return Ok(());
    }
    anyhow::ensure!(id == SIZE || id == SIZE_CACHED, "a picture size of a kind moho does not know ({id:08x})");
    let place: u32 = get(c)?;
    match place {
        LOCATION => {
            let _dc: i32 = get(c)?;
        }
        LOCATION_UNAVAILABLE => {}
        other => anyhow::bail!("a file's place of a kind moho does not know ({other:08x})"),
    }
    let _volume: i64 = get(c)?;
    let _local: i32 = get(c)?;
    let _secret: i64 = get(c)?;
    let _w: i32 = get(c)?;
    let _h: i32 = get(c)?;
    if id == SIZE {
        let _size: i32 = get(c)?;
    } else {
        let _bytes: Vec<u8> = get(c)?;
    }
    Ok(())
}

/// The formatting an app of this layer can read: what is newer is left out, and the words stay.
pub(super) fn entities_for(entities: &[E], layer: i32) -> Vec<E> {
    entities
        .iter()
        .filter(|e| match e {
            E::Underline(_) | E::Strike(_) | E::Blockquote(_) => layer >= LAYER_UNDERLINE,
            E::Spoiler(_) | E::CustomEmoji(_) => layer >= LAYER_SPOILER,
            _ => write_entity(e).is_some(),
        })
        .cloned()
        .collect()
}

fn write_entity(e: &E) -> Option<Vec<u8>> {
    let mut o = Vec::new();
    let mut plain = |id: u32, offset: i32, length: i32| {
        put(&mut o, id);
        put(&mut o, offset);
        put(&mut o, length);
    };
    match e {
        E::Unknown(e) => plain(E_UNKNOWN, e.offset, e.length),
        E::Mention(e) => plain(E_MENTION, e.offset, e.length),
        E::Hashtag(e) => plain(E_HASHTAG, e.offset, e.length),
        E::BotCommand(e) => plain(E_BOT_COMMAND, e.offset, e.length),
        E::Url(e) => plain(E_URL, e.offset, e.length),
        E::Email(e) => plain(E_EMAIL, e.offset, e.length),
        E::Bold(e) => plain(E_BOLD, e.offset, e.length),
        E::Italic(e) => plain(E_ITALIC, e.offset, e.length),
        E::Code(e) => plain(E_CODE, e.offset, e.length),
        E::Phone(e) => plain(E_PHONE, e.offset, e.length),
        E::Cashtag(e) => plain(E_CASHTAG, e.offset, e.length),
        E::BankCard(e) => plain(E_BANK_CARD, e.offset, e.length),
        E::Underline(e) => plain(E_UNDERLINE, e.offset, e.length),
        E::Strike(e) => plain(E_STRIKE, e.offset, e.length),
        E::Blockquote(e) => plain(E_BLOCKQUOTE, e.offset, e.length),
        E::Spoiler(e) => plain(E_SPOILER, e.offset, e.length),
        E::Pre(e) => {
            plain(E_PRE, e.offset, e.length);
            put(&mut o, e.language.clone());
        }
        E::TextUrl(e) => {
            plain(E_TEXT_URL, e.offset, e.length);
            put(&mut o, e.url.clone());
        }
        E::CustomEmoji(e) => {
            plain(E_CUSTOM_EMOJI, e.offset, e.length);
            put(&mut o, e.document_id);
        }
        // The end-to-end schema has room for a 32-bit number only.
        E::MentionName(e) => {
            let user = i32::try_from(e.user_id).ok()?;
            plain(E_MENTION_NAME, e.offset, e.length);
            put(&mut o, user);
        }
        _ => return None,
    }
    Some(o)
}

pub(super) fn write_entities(out: &mut Vec<u8>, entities: &[E]) {
    write_list(out, entities.iter().filter_map(write_entity).collect());
}

fn read_entity(c: &mut Cursor) -> Result<E> {
    use tl::types as t;
    let id: u32 = get(c)?;
    let (offset, length): (i32, i32) = (get(c)?, get(c)?);
    Ok(match id {
        E_UNKNOWN => t::MessageEntityUnknown { offset, length }.into(),
        E_MENTION => t::MessageEntityMention { offset, length }.into(),
        E_HASHTAG => t::MessageEntityHashtag { offset, length }.into(),
        E_BOT_COMMAND => t::MessageEntityBotCommand { offset, length }.into(),
        E_URL => t::MessageEntityUrl { offset, length }.into(),
        E_EMAIL => t::MessageEntityEmail { offset, length }.into(),
        E_BOLD => t::MessageEntityBold { offset, length }.into(),
        E_ITALIC => t::MessageEntityItalic { offset, length }.into(),
        E_CODE => t::MessageEntityCode { offset, length }.into(),
        E_PRE => t::MessageEntityPre { offset, length, language: get(c)? }.into(),
        E_TEXT_URL => t::MessageEntityTextUrl { offset, length, url: get(c)? }.into(),
        E_MENTION_NAME => t::MessageEntityMentionName { offset, length, user_id: i64::from(get::<i32>(c)?) }.into(),
        E_PHONE => t::MessageEntityPhone { offset, length }.into(),
        E_CASHTAG => t::MessageEntityCashtag { offset, length }.into(),
        E_BANK_CARD => t::MessageEntityBankCard { offset, length }.into(),
        E_UNDERLINE => t::MessageEntityUnderline { offset, length }.into(),
        E_STRIKE => t::MessageEntityStrike { offset, length }.into(),
        E_BLOCKQUOTE => t::MessageEntityBlockquote { collapsed: false, offset, length }.into(),
        E_SPOILER => t::MessageEntitySpoiler { offset, length }.into(),
        E_CUSTOM_EMOJI => t::MessageEntityCustomEmoji { offset, length, document_id: get(c)? }.into(),
        other => anyhow::bail!("formatting of a kind moho does not know ({other:08x})"),
    })
}

pub(super) fn read_entities(c: &mut Cursor) -> Result<Vec<E>> {
    list(c, read_entity)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor(b: &[u8]) -> Cursor<'_> {
        Cursor::from_slice(b)
    }

    #[test]
    fn attributes_are_written_as_the_end_to_end_schema_has_them() {
        let all = vec![video(true, 9, 640, 480), audio(true, 4, None, None, Some(vec![1, 2, 3])), A::ImageSize(tl::types::DocumentAttributeImageSize { w: 3, h: 4 }), A::Filename(tl::types::DocumentAttributeFilename { file_name: "a.txt".into() })];
        let mut out = Vec::new();
        write_attributes(&mut out, &all);
        // documentAttributeVideo#ef02ce6 flags duration w h, by hand.
        let mut expected = Vec::new();
        for n in [VECTOR, 4, 0x0ef02ce6, 1, 9, 640, 480] {
            expected.extend(n.to_le_bytes());
        }
        assert_eq!(&out[..expected.len()], &expected[..]);
        assert_eq!(read_attributes(&mut cursor(&out)).unwrap(), all);
    }

    #[test]
    fn a_sticker_from_an_official_app_is_read_with_its_set() {
        let mut b = Vec::new();
        for n in [VECTOR, 2, ATTR_STICKER] {
            put(&mut b, n);
        }
        put(&mut b, "👋".to_string());
        put(&mut b, STICKERS_SHORT_NAME);
        put(&mut b, "Waves".to_string());
        for n in [ATTR_IMAGE_SIZE, 512, 512] {
            put(&mut b, n);
        }
        let read = read_attributes(&mut cursor(&b)).unwrap();
        assert!(matches!(&read[0], A::Sticker(s) if s.alt == "👋" && matches!(&s.stickerset, tl::enums::InputStickerSet::ShortName(n) if n.short_name == "Waves")));
        assert!(matches!(&read[1], A::ImageSize(s) if s.w == 512), "what follows the sticker is read from the right place");
    }

    #[test]
    fn a_picture_size_is_read_past_in_each_of_its_shapes() {
        for (id, cached) in [(SIZE, false), (SIZE_CACHED, true)] {
            for place in [LOCATION, LOCATION_UNAVAILABLE] {
                let mut b = Vec::new();
                put(&mut b, id);
                put(&mut b, "m".to_string());
                put(&mut b, place);
                if place == LOCATION {
                    put(&mut b, 2i32);
                }
                put(&mut b, 1i64);
                put(&mut b, 2i32);
                put(&mut b, 3i64);
                put(&mut b, 90i32);
                put(&mut b, 90i32);
                if cached {
                    put(&mut b, vec![7u8; 5]);
                } else {
                    put(&mut b, 100i32);
                }
                put(&mut b, 0x1234_5678u32);
                let c = &mut cursor(&b);
                skip_photo_size(c).unwrap();
                assert_eq!(get::<u32>(c).unwrap(), 0x1234_5678);
            }
        }
    }

    #[test]
    fn formatting_an_older_app_cannot_read_is_left_out() {
        let bold: E = tl::types::MessageEntityBold { offset: 0, length: 1 }.into();
        let strike: E = tl::types::MessageEntityStrike { offset: 0, length: 1 }.into();
        let spoiler: E = tl::types::MessageEntitySpoiler { offset: 0, length: 1 }.into();
        let quote: E = tl::types::MessageEntityBlockquote { collapsed: true, offset: 0, length: 1 }.into();
        let all = vec![bold.clone(), strike.clone(), spoiler, quote];
        assert_eq!(entities_for(&all, 73), vec![bold.clone()]);
        assert_eq!(entities_for(&all, 143).len(), 3);
        assert_eq!(entities_for(&all, 144).len(), 4);
        let mut out = Vec::new();
        write_entities(&mut out, &[bold.clone(), strike.clone()]);
        assert_eq!(read_entities(&mut cursor(&out)).unwrap(), vec![bold, strike]);
        // A number of things that are not there is an end, not a wait.
        let mut lie = Vec::new();
        put(&mut lie, VECTOR);
        put(&mut lie, i32::MAX);
        assert!(read_entities(&mut cursor(&lie)).is_err());
    }
}
