//! One-to-one calls: everything about one that needs no connection to Telegram (talking to Telegram is `calls_flow`).
//!
//! What is here is pure and unit-tested: the call's key exchange, the emoji both people compare, the encryption and
//! framing of what the two apps say to each other while the media connects ("signaling"), and the call's stages as
//! Telegram's `phoneCall*` objects move it along.
//!
//! # Who holds what
//!
//! The media is WebRTC in the window (`lib/telegramcall.ts` in Moho 1). The call's key stays here: signaling is
//! encrypted and decrypted in the daemon, and the window reads and writes it as plain JSON. The media's own keys are
//! made by DTLS between the two ends; what the call's key protects is the exchange of the DTLS fingerprints, so
//! Telegram's servers cannot stand in the middle, and the emoji are how the two people check that. Neither the key nor
//! anything made from it is ever logged.
//!
//! # References
//!
//! core.telegram.org/api/end-to-end/voice-calls and /video-calls for the key exchange and the emoji;
//! Telegram Web A (Ajaxy/telegram-tt, GPL-3.0, as moho is) for the rest, which Telegram does not write down:
//! `src/api/gramjs/methods/phoneCallState.ts` (signaling encryption: MTProto 2.0's key derivation with AES-256-CTR),
//! `sctpSignaling.ts` (the SCTP framing) and `src/util/phoneCallEmojiConstants.ts` (the emoji, in Telegram's order).

use super::secret;
use grammers_client::tl;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, HashSet, VecDeque};
use zeroize::Zeroizing;

/// The version of Telegram's call library whose signaling the window speaks, as Web A advertises it. Two apps with no
/// version in common cannot hold a call.
pub const LIBRARY_VERSIONS: [&str; 1] = ["13.0.0"];
const MIN_LAYER: i32 = 65;
const MAX_LAYER: i32 = 92;

/// What this end can do, as every request about a call says it.
pub fn protocol() -> tl::enums::PhoneCallProtocol {
    tl::types::PhoneCallProtocol {
        udp_p2p: true,
        udp_reflector: true,
        min_layer: MIN_LAYER,
        max_layer: MAX_LAYER,
        library_versions: LIBRARY_VERSIONS.iter().map(|v| v.to_string()).collect(),
    }
    .into()
}

fn speaks_with(theirs: &tl::enums::PhoneCallProtocol) -> bool {
    let tl::enums::PhoneCallProtocol::Protocol(p) = theirs;
    p.library_versions.iter().any(|v| LIBRARY_VERSIONS.contains(&v.as_str()))
}

// ---------------------------------------------------------------------------------------------------------------
// The key exchange.

/// One side of a call's key exchange. It makes one key and is used up: a second exchange in the same call would let
/// somebody in the middle change the key after the emoji were compared.
pub struct Exchange {
    outgoing: bool,
    secret: Zeroizing<Vec<u8>>,
    p: Vec<u8>,
    /// `g_a` for the caller, `g_b` for the one called.
    pub public: Vec<u8>,
    /// What the caller committed to before seeing `g_b`: SHA256 of their `g_a`. Pinned when the call arrives.
    commitment: Vec<u8>,
}

/// What came out of it.
pub struct Agreed {
    pub key: Zeroizing<Vec<u8>>,
    pub fingerprint: i64,
    pub emojis: Vec<&'static str>,
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

const BAD_KEY: &str = "The other side's key did not check out, so the call was ended";

impl Exchange {
    /// `random` is Telegram's own random number, mixed into this side's (so a weak generator here is not the only
    /// thing the secret rests on).
    fn new(outgoing: bool, p: &[u8], g: i32, random: &[u8], commitment: Vec<u8>) -> Result<Exchange, String> {
        if !secret::good_config(p, g) {
            return Err("Telegram's key-exchange numbers do not check out, so no call was made".to_string());
        }
        // A public value outside the safe range is as good as impossible; another secret is drawn if it happens.
        for _ in 0..8 {
            let mut secret = Zeroizing::new(secret::random_exponent());
            for (s, r) in secret.iter_mut().zip(random) {
                *s ^= r;
            }
            let public = secret::power(&secret::g_bytes(g), &secret, p);
            if secret::good_public(&public, p) {
                return Ok(Exchange { outgoing, secret, p: p.to_vec(), public, commitment });
            }
        }
        Err("A key for the call could not be made".to_string())
    }

    /// The caller's side.
    pub fn calling(p: &[u8], g: i32, random: &[u8]) -> Result<Exchange, String> {
        let mut x = Exchange::new(true, p, g, random, Vec::new())?;
        x.commitment = sha256(&[&x.public]).to_vec();
        Ok(x)
    }

    /// The side being called, with the commitment the call arrived with.
    pub fn answering(p: &[u8], g: i32, random: &[u8], g_a_hash: &[u8]) -> Result<Exchange, String> {
        if g_a_hash.len() != 32 {
            return Err(BAD_KEY.to_string());
        }
        Exchange::new(false, p, g, random, g_a_hash.to_vec())
    }

    /// SHA256 of `g_a`: what `phone.requestCall` commits to.
    pub fn commitment(&self) -> &[u8] {
        &self.commitment
    }

    /// Works out the key from the other side's public value. The one called also checks that `g_a` is what was
    /// committed to. The fingerprint is the caller's to compare with Telegram's.
    pub fn agree(self, theirs: &[u8]) -> Result<Agreed, String> {
        if !self.outgoing && !same(&sha256(&[theirs]), &self.commitment) {
            return Err(BAD_KEY.to_string());
        }
        if !secret::good_public(theirs, &self.p) {
            return Err(BAD_KEY.to_string());
        }
        let key = Zeroizing::new(secret::power(theirs, &self.secret, &self.p));
        let g_a = if self.outgoing { &self.public } else { theirs };
        Ok(Agreed { fingerprint: secret::fingerprint(&key), emojis: emojis(&key, g_a), key })
    }
}

/// The four emoji both people see if nobody is in the middle: SHA256 of the key and `g_a`, as four numbers.
pub fn emojis(key: &[u8], g_a: &[u8]) -> Vec<&'static str> {
    sha256(&[key, g_a])
        .as_chunks::<8>()
        .0
        .iter()
        .map(|part| {
            let mut bytes = *part;
            bytes[0] &= 0x7f;
            EMOJI[(u64::from_be_bytes(bytes) % EMOJI.len() as u64) as usize]
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// SCTP: the reliable, ordered layer the signaling travels in.

const SCTP_PORT: u16 = 5000;
const SCTP_WINDOW: u32 = 0x50_0000;
const PPID_BINARY: u32 = 53;
const DATA: u8 = 0;
const INIT: u8 = 1;
const INIT_ACK: u8 = 2;
const SACK: u8 = 3;
const HEARTBEAT: u8 = 4;
const HEARTBEAT_ACK: u8 = 5;
const ABORT: u8 = 6;
const COOKIE_ECHO: u8 = 10;
const COOKIE_ACK: u8 = 11;
const STATE_COOKIE: u16 = 7;
/// Chunks held while an earlier one is missing.
const MAX_EARLY_CHUNKS: usize = 256;
const MAX_EARLY_BYTES: usize = 0x10_0000;
const MAX_TSN_GAP: u32 = 1024;
/// A payload is one chunk, as Web A sends it, unless it is too long for a chunk's 16-bit length.
const MAX_CHUNK: usize = 16 * 1024;
const FIRST_RETRY_MS: u64 = 1000;
const LAST_RETRY_MS: u64 = 8000;

fn crc32c(packet: &[u8]) -> u32 {
    let mut crc = !0u32;
    for (i, byte) in packet.iter().enumerate() {
        // The checksum's own four bytes count as zero.
        crc ^= u32::from(if (8..12).contains(&i) { 0 } else { *byte });
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
        }
    }
    !crc
}

fn be16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map(|s| u16::from_be_bytes([s[0], s[1]])).unwrap_or(0)
}

fn be32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]])).unwrap_or(0)
}

/// Whether bytes that arrived are framed as SCTP: both ports are 5000.
pub fn is_sctp(packet: &[u8]) -> bool {
    packet.len() >= 12 && be16(packet, 0) == SCTP_PORT && be16(packet, 2) == SCTP_PORT
}

/// A chunk that was sent and not yet acknowledged.
struct Unacked {
    tsn: u32,
    packet: Vec<u8>,
    sent_at: u64,
    tries: u32,
}

/// The association. The caller opens it; the one called waits, holding what it has to say.
///
/// Web A leaves sending again to chance; here what is not acknowledged goes again after a second, then two, four and
/// eight, since one lost message would leave the call connecting for ever.
struct Sctp {
    initiator: bool,
    tag: u32,
    initial_tsn: u32,
    tsn: u32,
    ssn: u16,
    peer_tag: Option<u32>,
    peer_initial_tsn: u32,
    /// The last number received with none missing before it.
    peer_tsn: u32,
    established: bool,
    cookie: Vec<u8>,
    /// The INIT or COOKIE ECHO waiting for its answer.
    handshake: Option<Unacked>,
    unacked: VecDeque<Unacked>,
    waiting: Vec<Vec<u8>>,
    early: BTreeMap<u32, (u8, Vec<u8>)>,
    early_bytes: usize,
    partial: Option<Vec<u8>>,
    out: Vec<Vec<u8>>,
    now: u64,
}

fn chunk(kind: u8, flags: u8, body: &[u8]) -> Vec<u8> {
    let mut c = vec![kind, flags];
    c.extend(((4 + body.len()) as u16).to_be_bytes());
    c.extend(body);
    c.resize(c.len().next_multiple_of(4), 0);
    c
}

impl Sctp {
    fn new(initiator: bool) -> Sctp {
        let tsn = rand::random();
        Sctp {
            initiator,
            // Zero means "no association yet".
            tag: rand::random::<u32>().max(1),
            initial_tsn: tsn,
            tsn,
            ssn: 0,
            peer_tag: None,
            peer_initial_tsn: 0,
            peer_tsn: 0,
            established: false,
            cookie: Vec::new(),
            handshake: None,
            unacked: VecDeque::new(),
            waiting: Vec::new(),
            early: BTreeMap::new(),
            early_bytes: 0,
            partial: None,
            out: Vec::new(),
            now: 0,
        }
    }

    fn packet(&self, tag: u32, chunk: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(12 + chunk.len());
        p.extend(SCTP_PORT.to_be_bytes());
        p.extend(SCTP_PORT.to_be_bytes());
        p.extend(tag.to_be_bytes());
        p.extend([0; 4]);
        p.extend(chunk);
        let crc = crc32c(&p);
        p[8..12].copy_from_slice(&crc.to_le_bytes());
        p
    }

    fn answer(&mut self, kind: u8, body: &[u8]) {
        let p = self.packet(self.peer_tag.unwrap_or(0), &chunk(kind, 0, body));
        self.out.push(p);
    }

    /// The body INIT and INIT ACK share.
    fn introduction(&self) -> Vec<u8> {
        let mut b = self.tag.to_be_bytes().to_vec();
        b.extend(SCTP_WINDOW.to_be_bytes());
        b.extend([0xff; 4]); // As many streams each way as there can be; only the first is used.
        b.extend(self.initial_tsn.to_be_bytes());
        b
    }

    fn handshake_with(&mut self, packet: Vec<u8>) {
        self.out.push(packet.clone());
        self.handshake = Some(Unacked { tsn: 0, packet, sent_at: self.now, tries: 1 });
    }

    fn send(&mut self, payload: Vec<u8>) {
        if !self.established {
            self.waiting.push(payload);
            if self.initiator && self.handshake.is_none() && self.peer_tag.is_none() {
                let init = self.packet(0, &chunk(INIT, 0, &self.introduction()));
                self.handshake_with(init);
            }
            return;
        }
        let pieces = payload.chunks(MAX_CHUNK).count();
        for (i, piece) in payload.chunks(MAX_CHUNK).enumerate() {
            let flags = if i == 0 { 2 } else { 0 } | if i + 1 == pieces { 1 } else { 0 };
            let mut body = self.tsn.to_be_bytes().to_vec();
            body.extend(0u16.to_be_bytes());
            body.extend(self.ssn.to_be_bytes());
            body.extend(PPID_BINARY.to_be_bytes());
            body.extend(piece);
            let packet = self.packet(self.peer_tag.unwrap_or(0), &chunk(DATA, flags, &body));
            self.out.push(packet.clone());
            self.unacked.push_back(Unacked { tsn: self.tsn, packet, sent_at: self.now, tries: 1 });
            self.tsn = self.tsn.wrapping_add(1);
        }
        self.ssn = self.ssn.wrapping_add(1);
    }

    fn establish(&mut self) {
        if self.established || self.peer_tag.is_none() {
            return;
        }
        self.established = true;
        self.handshake = None;
        for payload in std::mem::take(&mut self.waiting) {
            self.send(payload);
        }
    }

    /// Reads a packet; what it completed comes back, and answers wait in `out`.
    fn receive(&mut self, packet: &[u8]) -> Vec<Vec<u8>> {
        let mut got = Vec::new();
        if !is_sctp(packet) || packet[8..12] != crc32c(packet).to_le_bytes() {
            return got;
        }
        let tag = be32(packet, 4);
        let mut at = 12;
        while at + 4 <= packet.len() {
            let (kind, flags, length) = (packet[at], packet[at + 1], be16(packet, at + 2) as usize);
            if length < 4 || at + length > packet.len() {
                break;
            }
            let body = &packet[at + 4..at + length];
            at += length.next_multiple_of(4);
            if tag != if kind == INIT { 0 } else { self.tag } {
                continue;
            }
            match kind {
                INIT if body.len() >= 16 => self.asked(body),
                INIT_ACK if body.len() >= 16 => self.accepted(body),
                COOKIE_ECHO if !self.cookie.is_empty() && body == self.cookie => {
                    self.answer(COOKIE_ACK, &[]);
                    self.establish();
                }
                COOKIE_ACK => self.establish(),
                DATA if body.len() >= 12 => self.data(flags, body, &mut got),
                SACK if body.len() >= 12 => {
                    self.establish();
                    let upto = be32(body, 0);
                    self.unacked.retain(|u| u.tsn.wrapping_sub(upto).wrapping_sub(1) < 0x8000_0000);
                }
                HEARTBEAT => self.answer(HEARTBEAT_ACK, body),
                ABORT => self.start_over(),
                _ => {}
            }
        }
        got
    }

    /// The other side opens an association with us.
    fn asked(&mut self, body: &[u8]) {
        let (peer, tsn) = (be32(body, 0), be32(body, 12));
        // The same INIT again is one whose answer was lost: it is answered again and changes nothing.
        if self.peer_tag != Some(peer) || self.peer_initial_tsn != tsn {
            if self.established {
                self.start_over();
            }
            self.peer_tag = Some(peer);
            self.peer_initial_tsn = tsn;
            self.peer_tsn = tsn.wrapping_sub(1);
            self.cookie = [self.tag, peer, self.initial_tsn, tsn].iter().flat_map(|n| n.to_be_bytes()).collect();
        }
        let mut answer = self.introduction();
        answer.extend(STATE_COOKIE.to_be_bytes());
        answer.extend(((4 + self.cookie.len()) as u16).to_be_bytes());
        answer.extend(&self.cookie);
        self.answer(INIT_ACK, &answer);
    }

    /// Our INIT was answered: the cookie in the answer goes back.
    fn accepted(&mut self, body: &[u8]) {
        if self.established || !self.initiator {
            return;
        }
        let mut at = 16;
        while at + 4 <= body.len() {
            let (kind, length) = (be16(body, at), be16(body, at + 2) as usize);
            if length < 4 || at + length > body.len() {
                return;
            }
            if kind == STATE_COOKIE {
                self.peer_tag = Some(be32(body, 0));
                self.peer_initial_tsn = be32(body, 12);
                self.peer_tsn = self.peer_initial_tsn.wrapping_sub(1);
                let echo = self.packet(be32(body, 0), &chunk(COOKIE_ECHO, 0, &body[at + 4..at + length]));
                self.handshake_with(echo);
                return;
            }
            at += length.next_multiple_of(4);
        }
    }

    fn data(&mut self, flags: u8, body: &[u8], got: &mut Vec<Vec<u8>>) {
        if self.peer_tag.is_none() || be16(body, 4) != 0 || be32(body, 8) != PPID_BINARY {
            return;
        }
        self.establish();
        let ahead = be32(body, 0).wrapping_sub(self.peer_tsn.wrapping_add(1));
        if ahead == 0 {
            self.in_order(flags, &body[12..], got);
            while let Some((flags, piece)) = self.early.remove(&self.peer_tsn.wrapping_add(1)) {
                self.early_bytes -= piece.len();
                self.in_order(flags, &piece, got);
            }
        } else if ahead <= MAX_TSN_GAP && self.early.len() < MAX_EARLY_CHUNKS && self.early_bytes + body.len() <= MAX_EARLY_BYTES {
            // One missing before it. (A number already received is far "ahead", and falls through to the answer.)
            if let std::collections::btree_map::Entry::Vacant(slot) = self.early.entry(be32(body, 0)) {
                slot.insert((flags, body[12..].to_vec()));
                self.early_bytes += body.len() - 12;
            }
        }
        let mut sack = self.peer_tsn.to_be_bytes().to_vec();
        sack.extend(SCTP_WINDOW.to_be_bytes());
        sack.extend([0; 4]);
        self.answer(SACK, &sack);
    }

    fn in_order(&mut self, flags: u8, piece: &[u8], got: &mut Vec<Vec<u8>>) {
        self.peer_tsn = self.peer_tsn.wrapping_add(1);
        if flags & 2 != 0 {
            self.partial = Some(Vec::new());
        }
        let Some(partial) = self.partial.as_mut() else { return };
        partial.extend(piece);
        if partial.len() > MAX_INPUT {
            self.partial = None;
        } else if flags & 1 != 0 {
            got.extend(self.partial.take());
        }
    }

    /// The other side dropped the association: a new one is made, for what they had not acknowledged too.
    fn start_over(&mut self) {
        let mut fresh = Sctp::new(self.initiator);
        fresh.now = self.now;
        fresh.out = std::mem::take(&mut self.out);
        // A payload in pieces went out as several chunks; put back together, since pieces are numbered per association.
        let mut whole: Vec<u8> = Vec::new();
        for u in &self.unacked {
            let flags = u.packet[13];
            let length = be16(&u.packet, 14) as usize;
            if flags & 2 != 0 {
                whole.clear();
            }
            whole.extend(&u.packet[12 + 16..12 + length]);
            if flags & 1 != 0 {
                fresh.waiting.push(std::mem::take(&mut whole));
            }
        }
        fresh.waiting.append(&mut self.waiting);
        *self = fresh;
        if self.initiator && !self.waiting.is_empty() {
            let last = self.waiting.pop().unwrap_or_default();
            self.send(last);
        }
    }

    /// Sends again what has waited too long for an answer.
    fn again(&mut self) {
        let now = self.now;
        let due = |u: &Unacked| now.saturating_sub(u.sent_at) >= (FIRST_RETRY_MS << (u.tries - 1).min(3)).min(LAST_RETRY_MS);
        for u in self.handshake.iter_mut().chain(self.unacked.iter_mut().take(16)) {
            if due(u) {
                u.sent_at = now;
                u.tries += 1;
                self.out.push(u.packet.clone());
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The signaling: what the two apps say to each other, encrypted with the call's key.

/// Limits as Web A has them, which match Telegram's own library.
const MAX_INPUT: usize = 1024 * 1024;
const MAX_BODY: usize = 128 * 1024;
const MAX_OUTPUT: usize = 2 * 1024 * 1024;
/// How far behind the newest a message may arrive and still be read.
const SEQ_WINDOW: u32 = 64;

/// Both directions of a call's signaling.
pub struct Signal {
    key: Zeroizing<Vec<u8>>,
    outgoing: bool,
    seq: u32,
    newest: u32,
    seen: HashSet<u32>,
    sctp: Sctp,
    use_sctp: bool,
}

impl Signal {
    pub fn new(key: Zeroizing<Vec<u8>>, outgoing: bool, use_sctp: bool) -> Signal {
        Signal { key, outgoing, seq: 0, newest: 0, seen: HashSet::new(), sctp: Sctp::new(outgoing), use_sctp }
    }

    /// Encryption and decryption are the same XOR; `from_caller` is whose message it is.
    fn crypt(&self, msg_key: &[u8; 16], from_caller: bool, data: &mut [u8]) {
        use ctr::cipher::{KeyIvInit, StreamCipher};
        let x = if from_caller { 128 } else { 136 };
        let a = sha256(&[msg_key, &self.key[x..x + 36]]);
        let b = sha256(&[&self.key[x + 40..x + 76], msg_key]);
        let mut key = Zeroizing::new([0u8; 32]);
        key[..8].copy_from_slice(&a[..8]);
        key[8..24].copy_from_slice(&b[8..24]);
        key[24..].copy_from_slice(&a[24..]);
        let mut iv = [0u8; 16];
        iv[..4].copy_from_slice(&b[..4]);
        iv[4..12].copy_from_slice(&a[8..16]);
        iv[12..].copy_from_slice(&b[24..28]);
        ctr::Ctr128BE::<aes::Aes256>::new((&*key).into(), &iv.into()).apply_keystream(data);
    }

    fn msg_key(&self, from_caller: bool, plain: &[u8]) -> [u8; 16] {
        let x = 88 + if from_caller { 128 } else { 136 };
        let large = sha256(&[&self.key[x..x + 32], plain]);
        large[8..24].try_into().unwrap_or_default()
    }

    fn seal(&mut self, message: &Value) -> Vec<u8> {
        use std::io::Write;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let _ = gzip.write_all(message.to_string().as_bytes());
        self.seq += 1;
        let mut plain = self.seq.to_be_bytes().to_vec();
        plain.extend(gzip.finish().unwrap_or_default());
        let msg_key = self.msg_key(self.outgoing, &plain);
        self.crypt(&msg_key, self.outgoing, &mut plain);
        let mut body = msg_key.to_vec();
        body.extend(plain);
        body
    }

    /// Reads one encrypted message; `None` for one that is not from the other side, or was read already.
    fn open(&mut self, body: &[u8]) -> Option<Value> {
        if !(21..=MAX_BODY).contains(&body.len()) {
            return None;
        }
        let msg_key: [u8; 16] = body[..16].try_into().ok()?;
        let mut plain = body[16..].to_vec();
        self.crypt(&msg_key, !self.outgoing, &mut plain);
        if !same(&self.msg_key(!self.outgoing, &plain), &msg_key) {
            return None;
        }
        let seq = be32(&plain, 0);
        if seq == 0 || seq.saturating_add(SEQ_WINDOW) <= self.newest || !self.seen.insert(seq) {
            return None;
        }
        self.newest = self.newest.max(seq);
        let newest = self.newest;
        self.seen.retain(|s| s.saturating_add(SEQ_WINDOW) > newest);
        serde_json::from_slice(&unpacked(&plain[4..])?).ok()
    }

    /// A message from the window, as the packets to give Telegram.
    pub fn send(&mut self, message: &Value, now_ms: u64) -> Vec<Vec<u8>> {
        let body = self.seal(message);
        if !self.use_sctp {
            return vec![body];
        }
        self.sctp.now = now_ms;
        self.sctp.send(body);
        std::mem::take(&mut self.sctp.out)
    }

    /// Bytes from the other side: the messages in them, and the packets to answer with.
    pub fn receive(&mut self, data: &[u8], now_ms: u64) -> (Vec<Value>, Vec<Vec<u8>>) {
        if data.len() > MAX_INPUT {
            return (Vec::new(), Vec::new());
        }
        self.sctp.now = now_ms;
        let mut bodies = if is_sctp(data) { self.sctp.receive(data) } else { Vec::new() };
        if bodies.is_empty() {
            // Not framed (or an app that does not frame): the bytes are the message.
            bodies.push(data.to_vec());
        }
        let messages = bodies.iter().filter_map(|b| self.open(b)).collect();
        (messages, std::mem::take(&mut self.sctp.out))
    }

    /// What has gone unanswered for too long, to be sent again.
    pub fn again(&mut self, now_ms: u64) -> Vec<Vec<u8>> {
        self.sctp.now = now_ms;
        self.sctp.again();
        std::mem::take(&mut self.sctp.out)
    }
}

/// The JSON in a message: gzipped if it starts as gzip does, whose trailer must tell its true length.
fn unpacked(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read;
    if !data.starts_with(&[0x1f, 0x8b]) {
        return Some(data.to_vec());
    }
    let size = u32::from_le_bytes(data.get(data.len().checked_sub(4)?..)?.try_into().ok()?) as usize;
    if size == 0 || size > MAX_OUTPUT {
        return None;
    }
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data).take(size as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() == size).then_some(out)
}

// ---------------------------------------------------------------------------------------------------------------
// The call.

/// Where a call has got to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    /// Telegram has the call; none of the other person's devices has said it is ringing.
    Requesting,
    /// It is ringing at the other end.
    Ringing,
    /// Somebody is calling, and this end is ringing.
    Incoming,
    /// Picked up, and the keys are being exchanged.
    Exchanging,
    /// The keys are agreed: the window connects the media.
    Active,
    Ended,
}

impl Stage {
    pub fn word(self) -> &'static str {
        match self {
            Stage::Requesting => "requesting",
            Stage::Ringing => "ringing",
            Stage::Incoming => "incoming",
            Stage::Exchanging => "exchanging",
            Stage::Active => "active",
            Stage::Ended => "ended",
        }
    }
}

/// Why a call ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    Hangup,
    Busy,
    Missed,
    Disconnect,
    /// Picked up or turned down on another of the account's devices.
    Elsewhere,
}

impl Reason {
    pub fn word(self) -> &'static str {
        match self {
            Reason::Hangup => "hangup",
            Reason::Busy => "busy",
            Reason::Missed => "missed",
            Reason::Disconnect => "disconnect",
            Reason::Elsewhere => "elsewhere",
        }
    }

    pub fn of(reason: Option<&tl::enums::PhoneCallDiscardReason>) -> Reason {
        use tl::enums::PhoneCallDiscardReason as R;
        match reason {
            Some(R::Missed) => Reason::Missed,
            Some(R::Busy) => Reason::Busy,
            Some(R::Disconnect) => Reason::Disconnect,
            _ => Reason::Hangup,
        }
    }

    pub fn tl(self) -> tl::enums::PhoneCallDiscardReason {
        use tl::enums::PhoneCallDiscardReason as R;
        match self {
            Reason::Hangup | Reason::Elsewhere => R::Hangup,
            Reason::Busy => R::Busy,
            Reason::Missed => R::Missed,
            Reason::Disconnect => R::Disconnect,
        }
    }
}

/// What the flow has to do after something happened to a call.
#[derive(Debug, PartialEq)]
pub enum Do {
    /// Tell the windows how the call is now.
    Show,
    /// `phone.confirmCall`.
    Confirm { g_a: Vec<u8>, fingerprint: i64 },
    /// `phone.sendSignalingData`, in this order.
    Send(Vec<u8>),
    /// A message from the other app, for the window.
    Message(Value),
    /// `phone.discardCall`, because of something found wrong here.
    Discard(Reason),
}

/// One call, from the first ring to the end.
pub struct Call {
    pub id: i64,
    pub access_hash: i64,
    /// The other person.
    pub user_id: i64,
    pub outgoing: bool,
    pub video: bool,
    pub stage: Stage,
    exchange: Option<Exchange>,
    /// The key as agreed, until Telegram's `phoneCall` says how signaling is framed.
    agreed: Option<Agreed>,
    signal: Option<Signal>,
    /// Signaling that arrived before there was a key to read it with.
    early: Vec<Vec<u8>>,
    g_a_hash: Vec<u8>,
    pub emojis: Vec<&'static str>,
    pub p2p: bool,
    /// The relays, as WebRTC wants them.
    pub servers: Vec<Value>,
    /// Whether Telegram's configuration frames signaling with SCTP when the call itself does not say.
    pub sctp: bool,
    /// When the media connected, by the caller's clock (seconds).
    pub connected_at: Option<i64>,
    pub reason: Option<Reason>,
    /// Why it ended, in words a person can read.
    pub words: String,
    pub duration: i32,
    pub needs_rating: bool,
}

/// Whether a `DataJSON` of call settings frames signaling with SCTP: it does unless `network_signaling_nosctp` is set.
pub fn uses_sctp(settings: &tl::enums::DataJson) -> Option<bool> {
    let tl::enums::DataJson::Json(d) = settings;
    serde_json::from_str::<Value>(&d.data).ok()?.get("network_signaling_nosctp")?.as_bool().map(|off| !off)
}

/// Telegram's WebRTC relays as `RTCIceServer`s. Its older reflectors speak a protocol browsers do not, and are left out.
fn ice_servers(connections: &[tl::enums::PhoneConnection], p2p: bool) -> Vec<Value> {
    let mut out = Vec::new();
    for c in connections {
        let tl::enums::PhoneConnection::Webrtc(c) = c else { continue };
        let hosts: Vec<String> = [c.ip.clone(), if c.ipv6.is_empty() { String::new() } else { format!("[{}]", c.ipv6) }].into_iter().filter(|h| !h.is_empty()).collect();
        if c.turn {
            let urls: Vec<String> = hosts.iter().map(|h| format!("turn:{h}:{}", c.port)).collect();
            out.push(json!({ "urls": urls, "username": c.username, "credential": c.password }));
        }
        // STUN only tells this end its own address, which is of use only to a direct connection.
        if c.stun && p2p {
            let urls: Vec<String> = hosts.iter().map(|h| format!("stun:{h}:{}", c.port)).collect();
            out.push(json!({ "urls": urls }));
        }
    }
    out
}

impl Call {
    fn new(id: i64, access_hash: i64, user_id: i64, outgoing: bool, video: bool, stage: Stage) -> Call {
        Call {
            id,
            access_hash,
            user_id,
            outgoing,
            video,
            stage,
            exchange: None,
            agreed: None,
            signal: None,
            early: Vec::new(),
            g_a_hash: Vec::new(),
            emojis: Vec::new(),
            p2p: false,
            servers: Vec::new(),
            sctp: true,
            connected_at: None,
            reason: None,
            words: String::new(),
            duration: 0,
            needs_rating: false,
        }
    }

    /// A call this account made, from Telegram's answer to `phone.requestCall`.
    pub fn placed(answer: &tl::enums::PhoneCall, exchange: Exchange) -> Option<Call> {
        let tl::enums::PhoneCall::Waiting(w) = answer else { return None };
        let mut call = Call::new(w.id, w.access_hash, w.participant_id, true, w.video, if w.receive_date.is_some() { Stage::Ringing } else { Stage::Requesting });
        call.exchange = Some(exchange);
        Some(call)
    }

    /// A call somebody is making to this account.
    pub fn arrived(asked: &tl::types::PhoneCallRequested) -> Call {
        let mut call = Call::new(asked.id, asked.access_hash, asked.admin_id, false, asked.video, Stage::Incoming);
        call.g_a_hash = asked.g_a_hash.clone();
        call
    }

    pub fn input(&self) -> tl::enums::InputPhoneCall {
        tl::types::InputPhoneCall { id: self.id, access_hash: self.access_hash }.into()
    }

    pub fn over(&self) -> bool {
        self.stage == Stage::Ended
    }

    /// Picks up: this side's `g_b`, for `phone.acceptCall`.
    pub fn answer(&mut self, p: &[u8], g: i32, random: &[u8]) -> Result<Vec<u8>, String> {
        if self.stage != Stage::Incoming {
            return Err("That call is no longer ringing".to_string());
        }
        let exchange = Exchange::answering(p, g, random, &self.g_a_hash)?;
        let g_b = exchange.public.clone();
        self.exchange = Some(exchange);
        self.stage = Stage::Exchanging;
        Ok(g_b)
    }

    /// Ends it here. What Telegram is told is the caller's business (`Do::Discard`, or nothing).
    pub fn end(&mut self, reason: Reason, words: &str) {
        if self.over() {
            return;
        }
        self.stage = Stage::Ended;
        self.reason = Some(reason);
        self.words = words.to_string();
        // Nothing of the key outlives the call.
        self.exchange = None;
        self.agreed = None;
        self.signal = None;
        self.early.clear();
    }

    /// The reason that says what hanging up at this moment means: giving up on a call nobody took is a missed call,
    /// turning one down is "busy", as Telegram's own apps say it.
    pub fn hang_up_reason(&self) -> Reason {
        match self.stage {
            Stage::Requesting | Stage::Ringing => Reason::Missed,
            Stage::Incoming => Reason::Busy,
            _ => Reason::Hangup,
        }
    }

    /// How it ended, said to the person at this end.
    fn words_for(&self, reason: Reason, duration: i32) -> String {
        match (reason, self.outgoing) {
            (Reason::Busy, true) => "They are busy or turned the call down".to_string(),
            (Reason::Missed, true) => "Nobody answered".to_string(),
            (Reason::Missed, false) => "Missed call".to_string(),
            (Reason::Disconnect, _) => "The connection was lost".to_string(),
            (Reason::Elsewhere, _) => "Answered on another device".to_string(),
            _ if duration > 0 => format!("Call ended after {}", super::messages::for_how_long(duration)),
            _ => "Call ended".to_string(),
        }
    }

    fn broken(&mut self, why: &str) -> Vec<Do> {
        self.end(Reason::Disconnect, why);
        vec![Do::Discard(Reason::Disconnect), Do::Show]
    }

    /// Telegram says something about this call.
    pub fn update(&mut self, now: &tl::enums::PhoneCall, now_ms: u64) -> Vec<Do> {
        use tl::enums::PhoneCall as P;
        if self.over() {
            // The one thing that can still come is whether Telegram wants to know how it was.
            if let P::Discarded(d) = now {
                if d.need_rating && !self.needs_rating && self.connected_at.is_some() {
                    self.needs_rating = true;
                    return vec![Do::Show];
                }
            }
            return Vec::new();
        }
        match now {
            P::Waiting(w) => {
                if w.receive_date.is_some() && self.stage == Stage::Requesting {
                    self.stage = Stage::Ringing;
                    return vec![Do::Show];
                }
                Vec::new()
            }
            P::Accepted(a) => {
                if !self.outgoing {
                    // Picked up, and not here.
                    if self.stage == Stage::Incoming {
                        return self.elsewhere();
                    }
                    return Vec::new();
                }
                let Some(exchange) = self.exchange.take() else { return Vec::new() };
                if !speaks_with(&a.protocol) {
                    return self.broken("Their Telegram app is too old for a call with moho");
                }
                let g_a = exchange.public.clone();
                let agreed = match exchange.agree(&a.g_b) {
                    Ok(agreed) => agreed,
                    Err(why) => return self.broken(&why),
                };
                let fingerprint = agreed.fingerprint;
                self.agreed = Some(agreed);
                self.stage = Stage::Exchanging;
                vec![Do::Confirm { g_a, fingerprint }, Do::Show]
            }
            P::Call(c) => self.agreed_by_both(c, now_ms),
            P::Discarded(d) => {
                let reason = Reason::of(d.reason.as_ref());
                let duration = d.duration.unwrap_or(0);
                let words = self.words_for(reason, duration);
                self.duration = duration;
                self.needs_rating = d.need_rating && self.connected_at.is_some();
                self.end(reason, &words);
                vec![Do::Show]
            }
            P::Empty(_) => {
                self.end(Reason::Hangup, "Call ended");
                vec![Do::Show]
            }
            P::Requested(_) => Vec::new(),
        }
    }

    fn elsewhere(&mut self) -> Vec<Do> {
        self.end(Reason::Elsewhere, "Answered on another device");
        vec![Do::Show]
    }

    /// `phoneCall`: both sides have the key, and Telegram gives the relays.
    fn agreed_by_both(&mut self, c: &tl::types::PhoneCall, now_ms: u64) -> Vec<Do> {
        if self.stage == Stage::Active {
            return Vec::new();
        }
        if self.stage == Stage::Incoming {
            return self.elsewhere();
        }
        if !speaks_with(&c.protocol) {
            return self.broken("Their Telegram app is too old for a call with moho");
        }
        let agreed = match (self.agreed.take(), self.exchange.take()) {
            (Some(agreed), _) => agreed,
            (None, Some(exchange)) if !self.outgoing => match exchange.agree(&c.g_a_or_b) {
                Ok(agreed) => agreed,
                Err(why) => return self.broken(&why),
            },
            _ => return Vec::new(),
        };
        if agreed.fingerprint != c.key_fingerprint {
            return self.broken(BAD_KEY);
        }
        self.servers = ice_servers(&c.connections, c.p2p_allowed);
        if self.servers.is_empty() && !c.p2p_allowed {
            return self.broken("Telegram gave no relay this call could go through");
        }
        self.p2p = c.p2p_allowed;
        self.video = self.video || c.video;
        self.emojis = agreed.emojis;
        let sctp = c.custom_parameters.as_ref().and_then(uses_sctp).unwrap_or(self.sctp);
        self.signal = Some(Signal::new(agreed.key, self.outgoing, sctp));
        self.stage = Stage::Active;
        let mut todo = vec![Do::Show];
        for data in std::mem::take(&mut self.early) {
            todo.extend(self.heard(&data, now_ms));
        }
        todo
    }

    /// Signaling from the other app.
    pub fn heard(&mut self, data: &[u8], now_ms: u64) -> Vec<Do> {
        let Some(signal) = self.signal.as_mut() else {
            // It can overtake the key; what does is kept, within reason.
            if !self.over() && self.early.len() < 64 && data.len() <= MAX_INPUT {
                self.early.push(data.to_vec());
            }
            return Vec::new();
        };
        let (messages, answers) = signal.receive(data, now_ms);
        answers.into_iter().map(Do::Send).chain(messages.into_iter().map(Do::Message)).collect()
    }

    /// Something the window says to the other app.
    pub fn say(&mut self, message: &Value, now_ms: u64) -> Result<Vec<Do>, String> {
        let signal = self.signal.as_mut().ok_or("the call is not connected yet")?;
        Ok(signal.send(message, now_ms).into_iter().map(Do::Send).collect())
    }

    /// Asked every second while the call is on: what has to be sent again.
    pub fn again(&mut self, now_ms: u64) -> Vec<Do> {
        self.signal.as_mut().map(|s| s.again(now_ms)).unwrap_or_default().into_iter().map(Do::Send).collect()
    }
}

/// Telegram's 333 emoji for comparing keys, in its order.
#[rustfmt::skip]
const EMOJI: [&str; 333] = [
    "😉", "😍", "😛", "😭", "😱", "😡", "😎", "😴", "😵", "😈", "😬", "😇", "😏", "👮", "👷", "💂", "👶", "👨", "👩", "👴", "👵",
    "😻", "😽", "🙀", "👺", "🙈", "🙉", "🙊", "💀", "👽", "💩", "🔥", "💥", "💤", "👂", "👀", "👃", "👅", "👄", "👍", "👎", "👌",
    "👊", "✌", "✋", "👐", "👆", "👇", "👉", "👈", "🙏", "👏", "💪", "🚶", "🏃", "💃", "👫", "👪", "👬", "👭", "💅", "🎩", "👑",
    "👒", "👟", "👞", "👠", "👕", "👗", "👖", "👙", "👜", "👓", "🎀", "💄", "💛", "💙", "💜", "💚", "💍", "💎", "🐶", "🐺", "🐱",
    "🐭", "🐹", "🐰", "🐸", "🐯", "🐨", "🐻", "🐷", "🐮", "🐗", "🐴", "🐑", "🐘", "🐼", "🐧", "🐥", "🐔", "🐍", "🐢", "🐛", "🐝",
    "🐜", "🐞", "🐌", "🐙", "🐚", "🐟", "🐬", "🐋", "🐐", "🐊", "🐫", "🍀", "🌹", "🌻", "🍁", "🌾", "🍄", "🌵", "🌴", "🌳", "🌞",
    "🌚", "🌙", "🌎", "🌋", "⚡", "☔", "❄", "⛄", "🌀", "🌈", "🌊", "🎓", "🎆", "🎃", "👻", "🎅", "🎄", "🎁", "🎈", "🔮", "🎥",
    "📷", "💿", "💻", "☎", "📡", "📺", "📻", "🔉", "🔔", "⏳", "⏰", "⌚", "🔒", "🔑", "🔎", "💡", "🔦", "🔌", "🔋", "🚿", "🚽",
    "🔧", "🔨", "🚪", "🚬", "💣", "🔫", "🔪", "💊", "💉", "💰", "💵", "💳", "✉", "📫", "📦", "📅", "📁", "✂", "📌", "📎", "✒",
    "✏", "📐", "📚", "🔬", "🔭", "🎨", "🎬", "🎤", "🎧", "🎵", "🎹", "🎻", "🎺", "🎸", "👾", "🎮", "🃏", "🎲", "🎯", "🏈", "🏀",
    "⚽", "⚾", "🎾", "🎱", "🏉", "🎳", "🏁", "🏇", "🏆", "🏊", "🏄", "☕", "🍼", "🍺", "🍷", "🍴", "🍕", "🍔", "🍟", "🍗", "🍱",
    "🍚", "🍜", "🍡", "🍳", "🍞", "🍩", "🍦", "🎂", "🍰", "🍪", "🍫", "🍭", "🍯", "🍎", "🍏", "🍊", "🍋", "🍒", "🍇", "🍉", "🍓",
    "🍑", "🍌", "🍐", "🍍", "🍆", "🍅", "🌽", "🏡", "🏥", "🏦", "⛪", "🏰", "⛺", "🏭", "🗻", "🗽", "🎠", "🎡", "⛲", "🎢", "🚢",
    "🚤", "⚓", "🚀", "✈", "🚁", "🚂", "🚋", "🚎", "🚌", "🚙", "🚗", "🚕", "🚛", "🚨", "🚔", "🚒", "🚑", "🚲", "🚠", "🚜", "🚦",
    "⚠", "🚧", "⛽", "🎰", "🗿", "🎪", "🎭", "🇯🇵", "🇰🇷", "🇩🇪", "🇨🇳", "🇺🇸", "🇫🇷", "🇪🇸", "🇮🇹", "🇷🇺", "🇬🇧", "1⃣", "2⃣",
    "3⃣", "4⃣", "5⃣", "6⃣", "7⃣", "8⃣", "9⃣", "0⃣", "🔟", "❗", "❓", "♥", "♦", "💯", "🔗", "🔱", "🔴", "🔵", "🔶",
    "🔷",
];

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Telegram's own prime (core.telegram.org/api/auth), which every client is given.
    pub fn prime() -> Vec<u8> {
        hex::decode("c71caeb9c6b1c9048e6c522f70f13f73980d40238e3e21c14934d037563d930f48198a0aa7c14058229493d22530f4dbfa336f6e0ac925139543aed44cce7c3720fd51f69458705ac68cd4fe6b6b13abdc9746512969328454f18faf8c595f642477fe96bb2a941d5bcd1d4ac8cc49880708fa9b378e3c4f3a9060bee67cf9a4a4a695811051907e162753b56b0f6b410dba74d8a84b2a14b3144e0ef1284754fd17ed950d5965b4b9dd46582db1178d169c6bc465b0d6ff9ca3928fef5b9ae4e418fc15e83ebea0f87fa9ff5eed70050ded2849f47bf959d956850ce929851f0d8115f635b105ee2e4e15d04b2454bf6f4fadf034b10403119cd8e3b92fcc5b").unwrap()
    }

    fn requested(id: i64, commitment: &[u8], video: bool) -> tl::types::PhoneCallRequested {
        tl::types::PhoneCallRequested { video, id, access_hash: 7, date: 0, admin_id: 100, participant_id: 200, g_a_hash: commitment.to_vec(), protocol: protocol() }
    }

    fn waiting(id: i64, received: bool, video: bool) -> tl::enums::PhoneCall {
        tl::types::PhoneCallWaiting { video, id, access_hash: 7, date: 0, admin_id: 100, participant_id: 200, protocol: protocol(), receive_date: received.then_some(1) }.into()
    }

    fn accepted(id: i64, g_b: &[u8]) -> tl::enums::PhoneCall {
        tl::types::PhoneCallAccepted { video: false, id, access_hash: 7, date: 0, admin_id: 100, participant_id: 200, g_b: g_b.to_vec(), protocol: protocol() }.into()
    }

    fn active(id: i64, public: &[u8], fingerprint: i64, p2p: bool) -> tl::enums::PhoneCall {
        let relay = tl::types::PhoneConnectionWebrtc { turn: true, stun: true, id: 1, ip: "192.0.2.1".into(), ipv6: "2001:db8::1".into(), port: 1400, username: "u".into(), password: "p".into() };
        let old = tl::types::PhoneConnection { tcp: false, id: 2, ip: "192.0.2.2".into(), ipv6: String::new(), port: 500, peer_tag: vec![1] };
        tl::types::PhoneCall {
            p2p_allowed: p2p,
            video: false,
            conference_supported: false,
            id,
            access_hash: 7,
            date: 0,
            admin_id: 100,
            participant_id: 200,
            g_a_or_b: public.to_vec(),
            key_fingerprint: fingerprint,
            protocol: protocol(),
            connections: vec![old.into(), relay.into()],
            start_date: 0,
            custom_parameters: None,
        }
        .into()
    }

    fn discarded(id: i64, reason: Option<tl::enums::PhoneCallDiscardReason>, duration: i32, need_rating: bool) -> tl::enums::PhoneCall {
        tl::types::PhoneCallDiscarded { need_rating, need_debug: false, video: false, id, reason, duration: Some(duration) }.into()
    }

    /// Both ends of a call as far as the keys, with a stand-in for Telegram carrying what each says to the other.
    pub fn connected(video: bool, p2p: bool) -> (Call, Call) {
        let p = prime();
        let x = Exchange::calling(&p, 3, &[5; 256]).unwrap();
        let commitment = x.commitment().to_vec();
        let mut a = Call::placed(&waiting(9, false, video), x).unwrap();
        assert_eq!((a.stage, a.user_id), (Stage::Requesting, 200));
        let mut b = Call::arrived(&requested(9, &commitment, video));
        assert_eq!((b.stage, b.user_id, b.video), (Stage::Incoming, 100, video));
        assert_eq!(a.update(&waiting(9, true, video), 0), vec![Do::Show]);
        assert_eq!(a.stage, Stage::Ringing);
        let g_b = b.answer(&p, 3, &[9; 256]).unwrap();
        let todo = a.update(&accepted(9, &g_b), 0);
        let Do::Confirm { g_a, fingerprint } = &todo[0] else { panic!("{todo:?}") };
        assert_eq!(a.update(&active(9, &g_b, *fingerprint, p2p), 0), vec![Do::Show]);
        assert_eq!(b.update(&active(9, g_a, *fingerprint, p2p), 0), vec![Do::Show]);
        (a, b)
    }

    /// Everything `todo` sends goes to `to`, and what that answers comes back, until both are quiet. The messages
    /// each side's window would get are returned: (from's, to's).
    pub fn carry(from: &mut Call, to: &mut Call, todo: Vec<Do>, now: u64) -> (Vec<Value>, Vec<Value>) {
        let (mut at_from, mut at_to) = (Vec::new(), Vec::new());
        let mut queue: VecDeque<(bool, Vec<u8>)> = todo.into_iter().filter_map(|d| if let Do::Send(b) = d { Some((true, b)) } else { None }).collect();
        while let Some((to_to, bytes)) = queue.pop_front() {
            for d in if to_to { to.heard(&bytes, now) } else { from.heard(&bytes, now) } {
                match d {
                    Do::Send(b) => queue.push_back((!to_to, b)),
                    Do::Message(m) => if to_to { &mut at_to } else { &mut at_from }.push(m),
                    other => panic!("{other:?}"),
                }
            }
        }
        (at_from, at_to)
    }

    #[test]
    fn a_call_connects_and_both_people_see_the_same_emoji() {
        let (mut a, mut b) = connected(true, true);
        assert_eq!((a.stage, b.stage), (Stage::Active, Stage::Active));
        assert_eq!(a.emojis.len(), 4);
        assert_eq!(a.emojis, b.emojis);
        assert!(a.p2p && b.p2p);
        // The relay, and the direct lookup because the two may connect directly; not the old reflector.
        assert_eq!(a.servers, vec![json!({ "urls": ["turn:192.0.2.1:1400", "turn:[2001:db8::1]:1400"], "username": "u", "credential": "p" }), json!({ "urls": ["stun:192.0.2.1:1400", "stun:[2001:db8::1]:1400"] })]);
        // The caller speaks first, which opens the association; both ways then work.
        let hello = json!({ "@type": "InitialSetup", "ufrag": "abcd" });
        let todo = a.say(&hello, 0).unwrap();
        assert_eq!(carry(&mut a, &mut b, todo, 0), (vec![], vec![hello.clone()]));
        let todo = b.say(&json!({ "n": 1 }), 0).unwrap();
        assert_eq!(carry(&mut b, &mut a, todo, 0), (vec![], vec![json!({ "n": 1 })]));
    }

    #[test]
    fn the_one_called_may_speak_first_and_is_heard_once_the_caller_does() {
        let (mut a, mut b) = connected(false, false);
        // Only the relay when the call may not be direct.
        assert_eq!(a.servers.len(), 1);
        assert_eq!(b.say(&json!("first"), 0).unwrap(), vec![]);
        let todo = a.say(&json!("hello"), 0).unwrap();
        assert_eq!(carry(&mut a, &mut b, todo, 0), (vec![json!("first")], vec![json!("hello")]));
    }

    #[test]
    fn signaling_that_overtakes_the_key_is_read_once_there_is_one() {
        let (mut a, _) = connected(false, true);
        let p = prime();
        let x = Exchange::calling(&p, 3, &[]).unwrap();
        let mut c = Call::placed(&waiting(3, true, false), x).unwrap();
        for d in a.say(&json!("x"), 0).unwrap() {
            let Do::Send(b) = d else { panic!() };
            assert_eq!(c.heard(&b, 0), vec![]);
        }
        assert_eq!(c.early.len(), 1);
    }

    #[test]
    fn a_key_that_was_changed_on_the_way_ends_the_call() {
        let p = prime();
        // Somebody in the middle hands the one called another g_a than was committed to.
        let x = Exchange::calling(&p, 3, &[]).unwrap();
        let other = Exchange::calling(&p, 3, &[]).unwrap();
        let mut b = Call::arrived(&requested(9, x.commitment(), false));
        b.answer(&p, 3, &[]).unwrap();
        assert_eq!(b.update(&active(9, &other.public, 1, true), 0), vec![Do::Discard(Reason::Disconnect), Do::Show]);
        assert_eq!(b.words, BAD_KEY);
        // The right g_a with a fingerprint that is not the key's.
        let mut b = Call::arrived(&requested(9, x.commitment(), false));
        b.answer(&p, 3, &[]).unwrap();
        assert_eq!(b.update(&active(9, &x.public, 1, true), 0), vec![Do::Discard(Reason::Disconnect), Do::Show]);
        // The caller refuses numbers that would give the key away.
        for bad in [vec![0u8; 256], { let mut one = vec![0u8; 256]; one[255] = 1; one }, p.clone()] {
            let mut a = Call::placed(&waiting(9, true, false), Exchange::calling(&p, 3, &[]).unwrap()).unwrap();
            assert_eq!(a.update(&accepted(9, &bad), 0), vec![Do::Discard(Reason::Disconnect), Do::Show]);
        }
        // And a prime that is not one is not used at all.
        let mut p = prime();
        p[200] ^= 1;
        assert!(Exchange::calling(&p, 3, &[]).is_err());
        assert!(Exchange::answering(&prime(), 3, &[], &[1; 31]).is_err());
    }

    #[test]
    fn an_app_with_no_version_in_common_is_told_apart() {
        let x = Exchange::calling(&prime(), 3, &[]).unwrap();
        let g_b = x.public.clone();
        let mut a = Call::placed(&waiting(9, true, false), x).unwrap();
        let old = tl::types::PhoneCallProtocol { udp_p2p: true, udp_reflector: true, min_layer: 65, max_layer: 92, library_versions: vec!["2.4.4".into()] };
        let tl::enums::PhoneCall::Accepted(mut acc) = accepted(9, &g_b) else { panic!() };
        acc.protocol = old.into();
        assert_eq!(a.update(&acc.into(), 0), vec![Do::Discard(Reason::Disconnect), Do::Show]);
        assert!(a.words.contains("too old"));
    }

    #[test]
    fn each_way_a_call_ends_is_said() {
        use tl::enums::PhoneCallDiscardReason as R;
        let placed = || Call::placed(&waiting(9, true, false), Exchange::calling(&prime(), 3, &[]).unwrap()).unwrap();
        let arrived = || Call::arrived(&requested(9, &[0; 32], false));
        let end = |mut c: Call, r: Option<R>, secs: i32| {
            assert_eq!(c.update(&discarded(9, r, secs, false), 0), vec![Do::Show]);
            assert!(c.over() && c.exchange.is_none() && c.signal.is_none());
            (c.reason.unwrap(), c.words)
        };
        assert_eq!(end(placed(), Some(R::Busy), 0), (Reason::Busy, "They are busy or turned the call down".into()));
        assert_eq!(end(placed(), Some(R::Missed), 0), (Reason::Missed, "Nobody answered".into()));
        assert_eq!(end(arrived(), Some(R::Missed), 0), (Reason::Missed, "Missed call".into()));
        assert_eq!(end(arrived(), Some(R::Hangup), 0), (Reason::Hangup, "Call ended".into()));
        assert_eq!(end(connected(false, true).0, Some(R::Disconnect), 5), (Reason::Disconnect, "The connection was lost".into()));
        assert_eq!(end(connected(false, true).0, Some(R::Hangup), 65).0, Reason::Hangup);
        // Another of the account's devices took it: the ring stops here and nothing is told to Telegram.
        for taken in [accepted(9, &[1; 256]), active(9, &[1; 256], 4, true)] {
            let mut c = arrived();
            assert_eq!(c.update(&taken, 0), vec![Do::Show]);
            assert_eq!(c.reason, Some(Reason::Elsewhere));
        }
        // What hanging up means depends on how far the call got.
        assert_eq!(placed().hang_up_reason(), Reason::Missed);
        assert_eq!(arrived().hang_up_reason(), Reason::Busy);
        assert_eq!(connected(false, true).0.hang_up_reason(), Reason::Hangup);
        // Telegram's wish for a rating is kept only for a call that was held.
        let mut held = connected(false, true).0;
        held.connected_at = Some(1);
        held.end(Reason::Hangup, "Call ended");
        assert_eq!(held.update(&discarded(9, Some(R::Hangup), 65, true), 0), vec![Do::Show]);
        assert!(held.needs_rating);
        // A second key exchange in a call that has one changes nothing.
        let (mut a, _) = connected(false, true);
        let was = a.emojis.clone();
        assert_eq!(a.update(&accepted(9, &Exchange::calling(&prime(), 3, &[]).unwrap().public), 0), vec![]);
        assert_eq!(a.update(&active(9, &[2; 256], 4, true), 0), vec![]);
        assert_eq!((a.stage, a.emojis), (Stage::Active, was));
    }

    /// Made by running Web A's own `PhoneCallState.encode` and `generateEmojiFingerprint` (telegram-tt at 293ede7)
    /// with the key 00 01 02 ... ff: what the caller sends first, and what the one called sends first.
    const FROM_WEB_A: &str = "4ac564b534fea76f7cf32dd00adf564f078fa72eac068aedcc886b0d980b702ef41637df53ff2dc8ca6e37f82ad9da69d5ec44aa027eeec40fdf74c9febb5c44445aab8269df10d48ac27605c547f4143dd5edc392b8c7f1f9495d1ff11ad0";
    const TO_WEB_A: &str = "6edb4d530bf451c1c2395f5bdd62985e866c9faa8ce3682e2c117b1a0f9e94d890f0e2a491d789a2d31b9a0d3db50acf724b07313c174ca6efa6af1a12ab20f3f045d9ef2580d63b4a72926175ade24a1cea48f653d3f0b92e431710b8ce3a";

    #[test]
    fn it_reads_what_telegram_web_a_writes() {
        let key: Vec<u8> = (0..=255).collect();
        let g_a: Vec<u8> = (0..=255).rev().collect();
        assert_eq!(emojis(&key, &g_a).concat(), "🌵🍴👞🙀");
        let signal = |outgoing| Signal::new(Zeroizing::new(key.clone()), outgoing, false);
        let expected = json!({ "@type": "MediaState", "muted": true, "videoState": "inactive" });
        assert_eq!(signal(false).receive(&hex::decode(FROM_WEB_A).unwrap(), 0).0, vec![expected.clone()]);
        assert_eq!(signal(true).receive(&hex::decode(TO_WEB_A).unwrap(), 0).0, vec![expected]);
        // Not by the side that wrote it: each direction has keys of its own.
        assert!(signal(true).receive(&hex::decode(FROM_WEB_A).unwrap(), 0).0.is_empty());
    }

    #[test]
    fn a_message_is_read_once_and_only_whole() {
        let key = Zeroizing::new(vec![3u8; 256]);
        let mut a = Signal::new(key.clone(), true, false);
        let mut b = Signal::new(key, false, false);
        let sent: Vec<Vec<u8>> = (0..70).flat_map(|n| a.send(&json!({ "n": n }), 0)).collect();
        // Out of order is fine, twice is not, changed is not.
        assert_eq!(b.receive(&sent[1], 0).0, vec![json!({ "n": 1 })]);
        assert_eq!(b.receive(&sent[0], 0).0, vec![json!({ "n": 0 })]);
        assert!(b.receive(&sent[1], 0).0.is_empty());
        let mut changed = sent[2].clone();
        changed[30] ^= 1;
        assert!(b.receive(&changed, 0).0.is_empty());
        assert!(b.receive(&sent[2][..20], 0).0.is_empty());
        // One from long before the newest is not read.
        assert_eq!(b.receive(&sent[69], 0).0.len(), 1);
        assert!(b.receive(&sent[4], 0).0.is_empty());
        assert_eq!(b.receive(&sent[8], 0).0.len(), 1);
        // A gzip that lies about its length is refused.
        assert!(unpacked(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]).is_none());
        assert_eq!(unpacked(b"{}").unwrap(), b"{}");
    }

    #[test]
    fn crc32c_is_the_one_sctp_uses() {
        // RFC 3720's 32 bytes of 0xff, after twelve bytes that put the checksum's own field out of the way.
        let plain = |data: &[u8]| {
            let mut crc = !0u32;
            for b in data {
                crc ^= u32::from(*b);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 { (crc >> 1) ^ 0x82F6_3B78 } else { crc >> 1 };
                }
            }
            !crc
        };
        assert_eq!(plain(&[0xff; 32]), 0x62A8_AB43);
        let mut packet = vec![7u8; 40];
        packet[8..12].copy_from_slice(&[0; 4]);
        let of = plain(&packet);
        packet[8..12].copy_from_slice(&[1, 2, 3, 4]);
        assert_eq!(crc32c(&packet), of);
    }

    #[test]
    fn what_is_lost_is_sent_again_and_arrives_in_order() {
        let (mut a, mut b) = connected(false, true);
        // The opening packet is lost.
        let lost = a.say(&json!(0), 0).unwrap();
        assert_eq!(lost.len(), 1);
        assert!(a.again(500).is_empty());
        let again = a.again(1000);
        assert_eq!(again, lost);
        assert_eq!(carry(&mut a, &mut b, again, 1000).1, vec![json!(0)]);
        // One of three is lost: the two after it wait for it.
        let first = a.say(&json!(1), 2000).unwrap();
        let mut rest = a.say(&json!(2), 2000).unwrap();
        rest.extend(a.say(&json!(3), 2000).unwrap());
        assert_eq!(carry(&mut a, &mut b, rest, 2000).1, Vec::<Value>::new());
        let again = a.again(3000);
        assert!(again.starts_with(&first));
        assert_eq!(carry(&mut a, &mut b, again, 3000).1, vec![json!(1), json!(2), json!(3)]);
        // All of it acknowledged: nothing more to say, however long it takes.
        assert!(a.again(60_000).is_empty() && b.again(60_000).is_empty());
    }

    #[test]
    fn a_long_message_goes_in_pieces_and_a_dropped_association_is_made_again() {
        let key = Zeroizing::new(vec![3u8; 256]);
        let (mut a, mut b) = (Sctp::new(true), Sctp::new(false));
        let pump = |a: &mut Sctp, b: &mut Sctp| {
            let (mut at_a, mut at_b) = (Vec::new(), Vec::new());
            loop {
                let (x, y) = (std::mem::take(&mut a.out), std::mem::take(&mut b.out));
                if x.is_empty() && y.is_empty() {
                    return (at_a, at_b);
                }
                x.iter().for_each(|p| at_b.extend(b.receive(p)));
                y.iter().for_each(|p| at_a.extend(a.receive(p)));
            }
        };
        let long: Vec<u8> = (0..100_000u32).map(|n| n as u8).collect();
        a.send(long.clone());
        a.send(vec![1, 2, 3]);
        assert_eq!(pump(&mut a, &mut b), (vec![], vec![long.clone(), vec![1, 2, 3]]));
        assert!(a.unacked.is_empty());
        // The other side drops the association while a long message is on its way.
        a.send(long.clone());
        a.out.clear();
        let abort = b.packet(a.tag, &chunk(ABORT, 0, &[]));
        b = Sctp::new(false);
        assert!(a.receive(&abort).is_empty());
        assert_eq!(pump(&mut a, &mut b).1, vec![long]);
        // Somebody else's packet, and one damaged on the way, are not read.
        let mut damaged = a.packet(b.tag, &chunk(HEARTBEAT, 0, &[1; 4]));
        damaged[16] ^= 1;
        b.receive(&damaged);
        b.receive(&a.packet(b.tag ^ 1, &chunk(HEARTBEAT, 0, &[1; 4])));
        assert!(b.out.is_empty());
        drop(key);
    }

    #[test]
    fn telegrams_settings_say_how_signaling_is_framed() {
        let of = |s: &str| uses_sctp(&tl::types::DataJson { data: s.into() }.into());
        assert_eq!(of(r#"{"network_signaling_nosctp":true}"#), Some(false));
        assert_eq!(of(r#"{"network_signaling_nosctp":false}"#), Some(true));
        assert_eq!(of("{}"), None);
        assert_eq!(of("not json"), None);
    }

    /// Two ends of a call for a page that holds the media (scripts/check-telegram-call.mjs): run by hand with
    /// `--ignored`, it reads lines of `{"side":"a"|"b","say":message}` and writes lines of what each window gets.
    /// Every message goes through both ends' real encryption and framing; `{"drop":n}` loses the next n packets.
    #[test]
    #[ignore = "a bridge for scripts/check-telegram-call.mjs, which speaks to it over stdin"]
    fn bridge() {
        use std::io::{BufRead, Write};
        let (a, b) = connected(true, true);
        let started = std::time::Instant::now();
        let say = |v: Value| {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "@bridge {v}");
            let _ = out.flush();
        };
        say(json!({ "ready": { "a": a.emojis, "b": b.emojis } }));
        /// Both ends, how many packets are still to be lost, and those on their way (true: from `a`).
        type Ends = (Call, Call, u32, VecDeque<(bool, Vec<u8>)>);
        let ends: std::sync::Arc<std::sync::Mutex<Ends>> = std::sync::Arc::new(std::sync::Mutex::new((a, b, 0, VecDeque::new())));
        let pump = move |ends: &mut Ends| {
            while let Some((from_a, bytes)) = ends.3.pop_front() {
                if ends.2 > 0 {
                    ends.2 -= 1;
                    continue;
                }
                let now = started.elapsed().as_millis() as u64;
                for d in if from_a { ends.1.heard(&bytes, now) } else { ends.0.heard(&bytes, now) } {
                    match d {
                        Do::Send(b) => ends.3.push_back((!from_a, b)),
                        Do::Message(m) => say(json!({ "side": if from_a { "b" } else { "a" }, "hear": m })),
                        _ => {}
                    }
                }
            }
        };
        let timer = ends.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let mut ends = timer.lock().unwrap();
            let now = started.elapsed().as_millis() as u64;
            for d in ends.0.again(now) {
                if let Do::Send(b) = d { ends.3.push_back((true, b)) }
            }
            for d in ends.1.again(now) {
                if let Do::Send(b) = d { ends.3.push_back((false, b)) }
            }
            pump(&mut ends);
        });
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            let mut ends = ends.lock().unwrap();
            if let Some(n) = v["drop"].as_u64() {
                ends.2 = n as u32;
                continue;
            }
            let from_a = v["side"] == "a";
            let now = started.elapsed().as_millis() as u64;
            for d in if from_a { ends.0.say(&v["say"], now) } else { ends.1.say(&v["say"], now) }.unwrap() {
                if let Do::Send(b) = d { ends.3.push_back((from_a, b)) }
            }
            pump(&mut ends);
        }
    }
}
