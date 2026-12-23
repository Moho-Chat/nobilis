//! Interactive verification (SAS - "compare emoji"), between two of *our own*
//! logged-in sessions and, since `start_user_verification`, with somebody
//! else's identity as well - or by showing a QR code for the other device to
//! scan (`qr_code`). Doesn't change the existing
//! decrypt/share trust model
//! (`TrustRequirement::Untrusted`/`CollectStrategy::AllDevices` in
//! crypto.rs stay as-is) - verification here is purely informational/
//! trust-building for the user.
//!
//! Runs entirely over `m.key.verification.*` to-device events, which
//! already flow through the existing `crypto::receive_sync_changes` call
//! in mod.rs's sync loop - no new receive-side plumbing, only new code to
//! *query* state and *drive* the flow. `tick`, called once per sync
//! iteration (see mod.rs's run_sync), is that driving code: it notices
//! incoming requests and state changes the *other* session produced (ours
//! are driven directly by the RPC handlers below) and reflects them out as
//! events. Reusing the sync loop's own cadence this way - rather than
//! spawning a dedicated per-verification poll task - is simpler and still
//! plenty responsive: `/sync`'s long-poll returns as soon as a new
//! to-device event arrives server-side, same as any other Matrix event.

use super::crypto::CryptoSession;
use super::http;
use crate::accounts::MatrixAccountConfig;
use crate::state::AppState;
use anyhow::{Context, Result, bail};
use matrix_sdk_crypto::{QrVerification, Sas, SasState, VerificationRequest, VerificationRequestState};
use ruma_common::{DeviceId, UserId};
use std::sync::Arc;

/// One in-progress verification flow, keyed in Runtime by a generated id
/// (see runtime.rs's matrix_verifications doc comment). `request`/`sas`
/// are cheap Arc-backed clones (matrix-sdk-crypto's own design) - cloning
/// out of Runtime's map and calling methods on the clone still mutates the
/// one shared underlying flow, so most calls below don't need to touch the
/// entry; what this file adds itself is changed in place, one field at a time
/// (see `modify_matrix_verification`).
///
/// A flow is emoji or a scan, never both: taking up a `sas` clears `qr`, and
/// the answer to "do they match?" goes to the one that was asked about.
#[derive(Clone)]
pub struct ActiveVerification {
    pub account_id: String,
    pub flow_id: String,
    pub request: VerificationRequest,
    /// The emoji comparison. Once its emoji have been shown this is the one
    /// the answer is for, whatever the other end sends afterwards.
    pub sas: Option<Sas>,
    /// The scan, once the other side has read the code this one showed.
    ///
    /// A verification that transitions is either emoji or QR, and only the
    /// first was ever picked up here - so a scan arrived, the request moved
    /// on, and nothing in moho noticed. The other device then waited for a
    /// confirmation that was never coming.
    pub qr: Option<QrVerification>,
    /// The code, drawn once.
    ///
    /// Asking the crate for a QR code is not a read: `generate_qr_code` mints
    /// a fresh verification and re-transitions the request to it. Call it a
    /// second time on a flow the other side has already scanned and the scan
    /// is thrown away, two verifications exist for one flow, and the crate
    /// cancels both - which is exactly what a window redrawing its dialog
    /// does. So it is generated once and kept.
    qr_svg: Option<String>,
    /// The last QR state this told the window about.
    ///
    /// The object exists from the moment the flow turns into a QR one, which
    /// is *before* anybody has scanned anything - so its own state is what
    /// says whether there is a question to ask, and asking it early produces
    /// a prompt that cannot be answered.
    qr_state: Option<String>,
    emoji_emitted: bool,
}

impl ActiveVerification {
    fn new(account_id: &str, request: VerificationRequest) -> Self {
        Self {
            account_id: account_id.to_string(),
            flow_id: request.flow_id().as_str().to_string(),
            request,
            sas: None,
            qr: None,
            qr_svg: None,
            qr_state: None,
            emoji_emitted: false,
        }
    }

    /// Whether somebody here is in the middle of this one, as against being
    /// asked for it: ours from the start, theirs once it has been accepted.
    fn under_way(&self) -> bool {
        self.request.we_started() || !matches!(self.request.state(), VerificationRequestState::Requested { .. })
    }
}

async fn account_session(state: &AppState, account_id: &str) -> Result<(MatrixAccountConfig, Arc<CryptoSession>)> {
    let config = state.accounts.get_matrix(account_id).context("no such Matrix account")?;
    let session = state.runtime.get_matrix_machine(account_id).context("account is not connected")?;
    Ok((config, session))
}

/// This account's other known devices (from the last `/keys/query`) -
/// candidates to start a verification with. Excludes our own current
/// device - verifying "yourself" isn't a meaningful flow.
pub async fn list_own_devices(state: &AppState, account_id: &str) -> Result<Vec<serde_json::Value>> {
    let (config, session) = account_session(state, account_id).await?;
    let own_user_id = UserId::parse(&config.user_id).context("invalid own user_id")?;
    let own_device_id = session.machine.device_id();
    let devices = session.machine.get_user_devices(&own_user_id, None).await.context("get_user_devices")?;
    Ok(devices
        .devices()
        .filter(|d| d.device_id() != own_device_id)
        .map(|d| {
            serde_json::json!({
                "deviceId": d.device_id().to_string(),
                "displayName": d.display_name(),
                "verified": d.is_verified(),
            })
        })
        .collect())
}

/// Deletes (logs out) one of this account's own *other* sessions.
/// Requires the account password - deleting a device is UIA-gated by the
/// Matrix spec (see http.rs's delete_with_password_uia), unlike most
/// authenticated C-S API calls which only need a valid access token.
pub async fn delete_device(state: &AppState, account_id: &str, device_id: &str, password: &str) -> Result<()> {
    let (config, _session) = account_session(state, account_id).await?;
    let base = config.homeserver_url.trim_end_matches('/');
    let url = format!("{base}/_matrix/client/v3/devices/{}", url::form_urlencoded::byte_serialize(device_id.as_bytes()).collect::<String>());
    http::delete_with_password_uia(&url, &config.access_token, &config.user_id, password).await.context("deleting device")?;
    Ok(())
}

/// Where this account stands on cross-signing.
///
/// Three separate questions, and the client needs all three to say anything
/// useful: whether an identity exists at all, whether this device holds the
/// private keys that identity is made of, and whether this device has been
/// signed by it. A client holding no keys can still be *verified by* another
/// session; a client holding all three can verify anybody.
pub async fn cross_signing_status(state: &AppState, account_id: &str) -> Result<serde_json::Value> {
    let (config, session) = account_session(state, account_id).await?;
    let own_user_id = UserId::parse(&config.user_id).context("invalid own user_id")?;
    let status = session.cross_signing_status().await;
    let identity = session.machine.get_identity(&own_user_id, None).await.ok().flatten();
    let own_device = session
        .machine
        .get_device(&own_user_id, session.machine.device_id(), None)
        .await
        .ok()
        .flatten();
    Ok(serde_json::json!({
        "accountId": account_id,
        // Published on the homeserver, by this client or any other.
        "hasIdentity": identity.is_some(),
        "hasMaster": status.has_master,
        // What this device can do: sign your own devices, and sign other
        // people.
        "canSignDevices": status.has_self_signing,
        "canSignOthers": status.has_user_signing,
        // Whether this session itself is signed by that identity, which is
        // what every other client draws its shield from.
        "thisDeviceSigned": own_device.map(|d| d.is_cross_signed_by_owner()).unwrap_or(false),
        // A password is what the homeserver asks for before it will publish
        // signing keys, and an account signed in by token has none stored.
        "canBootstrap": !config.password.is_empty(),
    }))
}

/// Creates this account's cross-signing identity, where it has none.
pub async fn bootstrap_cross_signing(state: &AppState, account_id: &str, password: &str) -> Result<()> {
    let (config, session) = account_session(state, account_id).await?;
    let password = if password.is_empty() { config.password.clone() } else { password.to_string() };
    if password.is_empty() {
        bail!("your homeserver asks for your password before it will publish signing keys");
    }
    session
        .bootstrap_cross_signing(&config.homeserver_url, &config.access_token, &config.user_id, &password)
        .await?;
    state.events.emit(
        "matrixCrossSigning",
        cross_signing_status(state, account_id).await.unwrap_or_else(|_| serde_json::json!({ "accountId": account_id })),
    );
    Ok(())
}

fn status_event(v: &ActiveVerification, state: &str) -> serde_json::Value {
    serde_json::json!({
        "accountId": v.account_id,
        "verificationId": v.flow_id,
        "state": state,
        // Who is on the other end. For one of your own sessions this is you
        // and the device is the interesting half; for somebody else it is
        // the whole point, and a dialog that cannot say whose emoji these
        // are is a dialog nobody should press yes on.
        "otherUser": v.request.other_user().as_str(),
        "otherDevice": v.request.other_device_id().map(|d| d.to_string()),
        "isSelf": v.request.other_user() == v.request.own_user_id(),
    })
}

/// Starts verifying one of this account's own other devices. Only one
/// active verification per account for v1 - starting a new one cancels
/// any existing one first (best-effort - a cancel failing to send doesn't
/// block starting the new flow, it'll just time out on its own).
pub async fn start_verification(
    state: &AppState,
    account_id: &str,
    user_id: Option<&str>,
    device_id: &str,
) -> Result<String> {
    let (config, session) = account_session(state, account_id).await?;

    for old_id in state.runtime.matrix_verification_ids_for_account(account_id) {
        let _ = cancel(state, account_id, &old_id).await;
    }

    // Somebody else's device, or one of ours where none is named. The flow is
    // the same either way - emoji over to-device events - and what differs is
    // which key ends up signing the result: your self-signing key for your
    // own devices, your user-signing key for anybody else's.
    let whose = user_id.filter(|id| !id.is_empty()).unwrap_or(&config.user_id);
    let whose_user_id = UserId::parse(whose).context("invalid user id")?;
    let device_id_ruma = <&DeviceId>::from(device_id);
    let device = session
        .machine
        .get_device(&whose_user_id, device_id_ruma, None)
        .await
        .context("get_device")?
        .with_context(|| format!("unknown device {device_id}"))?;

    let (request, outgoing) = device.request_verification();
    let flow_id = request.flow_id().as_str().to_string();
    session
        .send_verification_request(&config.homeserver_url, &config.access_token, outgoing)
        .await
        .context("sending verification request")?;

    let v = ActiveVerification::new(account_id, request);
    state.events.emit("matrixVerificationStatus", status_event(&v, "requested"));
    state.runtime.insert_matrix_verification(account_id, &flow_id, v);
    Ok(flow_id)
}

/// Starts verifying another person.
///
/// Not the same gesture as verifying one of your own sessions, and not the
/// same transport: there is no device to address it to until the two of you
/// have agreed which devices you are talking about, so the request goes into
/// the room you share as an ordinary message. Element does the same, which is
/// why one sent from there arrives as a direct message invitation rather than
/// as anything that looks like verification.
///
/// The direct message is made if there is not one already - asking somebody
/// to verify is asking them something, and a client that could only do it in
/// rooms that happened to exist would refuse most of the time.
pub async fn start_user_verification(state: &AppState, account_id: &str, user_id: &str) -> Result<String> {
    let (config, session) = account_session(state, account_id).await?;

    for old_id in state.runtime.matrix_verification_ids_for_account(account_id) {
        let _ = cancel(state, account_id, &old_id).await;
    }

    let whose = UserId::parse(user_id).context("that is not a Matrix address")?;
    if whose.as_str() == config.user_id {
        bail!("that is this account - verify one of its sessions instead");
    }
    let identity = session
        .machine
        .get_identity(&whose, None)
        .await
        .context("looking them up")?
        .and_then(|identity| identity.other())
        .context("they have no cross-signing identity to verify against")?;

    // The room to carry it, made if there is not one.
    let buffer_id = super::open_dm(state, account_id, user_id, user_id).await.context("opening a direct message")?;
    let room_id = state
        .runtime
        .get_matrix_room(&buffer_id)
        .context("that direct message has no room yet - try again in a moment")?;
    let room = ruma_common::RoomId::parse(&room_id).context("invalid room id")?;

    // An ordinary room message, encrypted where the room is: a request to
    // verify is a message like any other until the other end answers it.
    let content = serde_json::to_value(identity.verification_request_content(None))
        .context("building the verification request")?;
    let event_id = super::send_room_event(state, account_id, &buffer_id, &room_id, content).await?;
    let event = ruma_common::EventId::parse(&event_id).context("the server returned an event id this client cannot read")?;

    let request = identity.request_verification(&room, &event, None);
    let flow_id = request.flow_id().as_str().to_string();
    let v = ActiveVerification::new(account_id, request);
    state.events.emit("matrixVerificationStatus", status_event(&v, "requested"));
    state.runtime.insert_matrix_verification(account_id, &flow_id, v);
    state.runtime.note_matrix_verification_peer(account_id, user_id);
    Ok(flow_id)
}

/// Accepts or declines an incoming verification request (one the *other*
/// session started - see tick's incoming-request scan below).
/// Answers a scan: the other device read the code and is waiting to be told
/// that it showed a tick.
///
/// Refusing is not the same as doing nothing. A scan that did not happen, or
/// happened on a screen somebody else was holding, is the case this question
/// exists for - so "no" cancels the flow rather than quietly leaving it open.
async fn confirm_scan(
    state: &AppState,
    config: &MatrixAccountConfig,
    session: &Arc<CryptoSession>,
    account_id: &str,
    verification_id: &str,
    qr: &QrVerification,
    scanned: bool,
) -> Result<()> {
    if !scanned {
        if let Some(outgoing) = qr.cancel() {
            let _ = session.send_verification_request(&config.homeserver_url, &config.access_token, outgoing).await;
        }
        state.events.emit(
            "matrixVerificationResult",
            serde_json::json!({ "accountId": account_id, "verificationId": verification_id, "success": false, "error": "the scan was not confirmed" }),
        );
        state.runtime.remove_matrix_verification(account_id, verification_id);
        return Ok(());
    }

    // Which of the five states it is in, because "nothing happened" is the
    // one answer this must never give. Started means their scan has not
    // reached us yet; Confirmed means it has already been answered and the
    // other side is what we are waiting on.
    let before = qr.state();
    let Some(outgoing) = qr.confirm_scanning() else {
        tracing::info!("matrix[{account_id}]: a scan was confirmed while the code was in state {before:?}");
        match before {
            // Already finished. Both of these mean the flow got where it was
            // going without this press, which is a success arriving out of
            // order rather than a failure - and telling somebody their
            // verification failed when the device is verified is worse than
            // saying nothing.
            matrix_sdk_crypto::QrVerificationState::Confirmed
            | matrix_sdk_crypto::QrVerificationState::Done { .. } => {
                state.events.emit(
                    "matrixVerificationResult",
                    serde_json::json!({ "accountId": account_id, "verificationId": verification_id, "success": true }),
                );
                state.runtime.remove_matrix_verification(account_id, verification_id);
                return Ok(());
            }
            matrix_sdk_crypto::QrVerificationState::Started => {
                bail!("the other device has not sent its scan yet - give it a moment and try again")
            }
            other => bail!("this scan cannot be confirmed from {other:?}"),
        }
    };
    session
        .send_verification_request(&config.homeserver_url, &config.access_token, outgoing)
        .await
        .context("sending the scan confirmation")?;
    // The same half that matters for emoji: both sides agreeing is private
    // until the signatures are published, and a device verified here would
    // still read as unverified everywhere else without it. A QR flow queues
    // those on the machine rather than handing them back, so they go out the
    // way every other queued request does.
    session.process_outgoing_requests(&config.homeserver_url, &config.access_token).await;
    if qr.is_done() {
        if let Err(e) = session.machine.query_missing_secrets_from_other_sessions().await {
            tracing::warn!("matrix: could not ask for the cross-signing keys: {e}");
        }
        state.events.emit(
            "matrixVerificationResult",
            serde_json::json!({ "accountId": account_id, "verificationId": verification_id, "success": true }),
        );
        state.runtime.remove_matrix_verification(account_id, verification_id);
    }
    Ok(())
}

/// The QR code for a verification, as an SVG to draw.
///
/// The method Element offers first and the one most people use: point one
/// device at the other rather than reading seven pictures aloud in the same
/// order. Until this existed, verifying moho from Element meant Element
/// offering to scan and moho having nothing to be scanned.
///
/// This is the showing half only. Scanning one needs a camera or a picture to
/// read, which is its own piece of work - and the showing half is the useful
/// one on a desktop, because the device with the camera is the phone.
///
/// Answers None rather than an error where a code cannot be made. That is the
/// ordinary case for a reason worth knowing: a QR code proves an identity the
/// other side can already check, so it needs cross-signing set up. Without it
/// there is nothing to encode, and emoji remain the way through.
pub async fn qr_code(state: &AppState, account_id: &str, verification_id: &str) -> Result<Option<String>> {
    let Some(v) = state.runtime.get_matrix_verification(account_id, verification_id) else {
        bail!("no such verification");
    };
    // Drawn once. See the field's own comment: asking again is destructive.
    if let Some(svg) = &v.qr_svg {
        return Ok(Some(svg.clone()));
    }
    // Emoji were chosen: making a code now would take the flow away from them.
    if v.sas.is_some() {
        return Ok(None);
    }
    let Some(qr) = v.request.generate_qr_code().await.context("making the QR code")? else {
        // Why there is none, which is otherwise unanswerable from outside.
        // A code needs three things and the absence of any one of them looks
        // identical from the window: this session holding the master key, the
        // other side saying it can scan, and both sides past "ready". Saying
        // which is missing turns "no code appeared" into a fact.
        let theirs = v
            .request
            .their_supported_methods()
            .map(|m| m.iter().map(|m| m.to_string()).collect::<Vec<_>>().join(", "))
            .unwrap_or_else(|| "not yet known".to_string());
        let held = match state.runtime.get_matrix_machine(account_id) {
            Some(session) => {
                let status = session.machine.cross_signing_status().await;
                format!("master {}, self-signing {}", status.has_master, status.has_self_signing)
            }
            None => "no crypto session".to_string(),
        };
        tracing::info!(
            "matrix[{account_id}]: no QR code for this verification - the other side offers [{theirs}], we are in state {:?}, and we hold {held}",
            v.request.state()
        );
        return Ok(None);
    };
    // What is actually in the code, said once. MSC1543's payload begins with
    // the ASCII "MATRIX", a version byte and a mode byte, and the mode is the
    // part worth knowing: 0 verifies another person, 1 says "I hold the
    // master key and I am vouching for you", 2 says "I do not hold it, please
    // vouch for me". Which of the three a client offers is the difference
    // between a verification that will work and one that will be refused at
    // the far end, and a picture on a screen says none of it.
    let payload = qr.to_bytes().context("reading the QR payload")?;
    tracing::info!(
        "matrix[{account_id}]: QR code ready - {} bytes, magic {:?}, version {}, mode {}",
        payload.len(),
        String::from_utf8_lossy(&payload[..payload.len().min(6)]),
        payload.get(6).copied().unwrap_or(0),
        payload.get(7).copied().unwrap_or(0),
    );
    let code = qr.to_qr_code().context("encoding the QR code")?;
    // SVG rather than a bitmap: the daemon has no idea how large this will be
    // drawn, and a QR code scaled up from a fixed grid of pixels is a QR code
    // a camera has to work harder to read.
    let svg = code
        .render()
        .min_dimensions(240, 240)
        .dark_color(qrcode::render::svg::Color("#000000"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build();
    let drawn = svg.clone();
    state.runtime.modify_matrix_verification(account_id, verification_id, |v| {
        v.qr = Some(qr);
        v.qr_svg = Some(drawn);
    });
    Ok(Some(svg))
}

pub async fn respond_to_request(state: &AppState, account_id: &str, verification_id: &str, accept: bool) -> Result<()> {
    let (config, session) = account_session(state, account_id).await?;
    let v = state.runtime.get_matrix_verification(account_id, verification_id).context("no such verification")?;

    let outgoing = if accept { v.request.accept() } else { v.request.cancel() };
    if let Some(outgoing) = outgoing {
        session.send_verification_request(&config.homeserver_url, &config.access_token, outgoing).await.context("sending verification response")?;
    }

    if accept {
        state.events.emit("matrixVerificationStatus", status_event(&v, "ready"));
    } else {
        state.events.emit(
            "matrixVerificationResult",
            serde_json::json!({ "accountId": account_id, "verificationId": verification_id, "success": false, "error": "declined" }),
        );
        state.runtime.remove_matrix_verification(account_id, verification_id);
    }
    Ok(())
}

/// Confirms ("they match") or rejects ("they don't") the emoji comparison.
pub async fn confirm_sas(state: &AppState, account_id: &str, verification_id: &str, matches: bool) -> Result<()> {
    let (config, session) = account_session(state, account_id).await?;
    let v = state.runtime.get_matrix_verification(account_id, verification_id).context("no such verification")?;
    // A scan gets here too. The two flows ask the same question - "did the
    // other device agree?" - and the same button answers it, so they share a
    // method rather than making a window decide which one it is in. Emoji
    // first: a code may have been drawn before the other end chose emoji, and
    // an answer about emoji is not an answer about that code.
    let Some(sas) = v.sas.clone() else {
        let qr = v.qr.clone().context("verification has not reached the emoji stage yet")?;
        return confirm_scan(state, &config, &session, account_id, verification_id, &qr, matches).await;
    };
    // "They match" is about emoji somebody has seen.
    if matches && !v.emoji_emitted {
        bail!("verification has not reached the emoji stage yet");
    }

    if matches {
        let (requests, signature_upload) = sas.confirm().await.context("confirm")?;
        for req in requests {
            session.send_verification_request(&config.homeserver_url, &config.access_token, req).await.context("sending confirmation")?;
        }
        // The half that makes it mean something anywhere else. Both sides
        // agreeing is a private fact until this is published: without it a
        // device verified here still reads as unverified in Element, which is
        // exactly the complaint this path was written to answer.
        if let Some(upload) = signature_upload {
            session
                .post_signatures(&config.homeserver_url, &config.access_token, &upload)
                .await
                .context("publishing the signature for this verification")?;
        }
        if sas.is_done() {
            // Now that the other session trusts this one, ask it for the
            // cross-signing keys this client does not hold. Nothing to send
            // and nothing to wait for: the answer arrives as a to-device
            // secret through the sync loop already running.
            if let Err(e) = session.machine.query_missing_secrets_from_other_sessions().await {
                tracing::warn!("matrix: could not ask for the cross-signing keys: {e}");
            }
            state.events.emit(
                "matrixVerificationResult",
                serde_json::json!({ "accountId": account_id, "verificationId": verification_id, "success": true }),
            );
            state.runtime.remove_matrix_verification(account_id, verification_id);
        }
    } else {
        cancel(state, account_id, verification_id).await?;
    }
    Ok(())
}

/// Cancels an in-progress verification (any stage) from our side.
pub async fn cancel(state: &AppState, account_id: &str, verification_id: &str) -> Result<()> {
    let (config, session) = account_session(state, account_id).await?;
    let v = state.runtime.get_matrix_verification(account_id, verification_id).context("no such verification")?;

    let outgoing = match &v.sas {
        Some(sas) => sas.cancel(),
        None => v.request.cancel(),
    };
    if let Some(outgoing) = outgoing {
        session.send_verification_request(&config.homeserver_url, &config.access_token, outgoing).await.context("sending cancellation")?;
    }

    state.events.emit(
        "matrixVerificationResult",
        serde_json::json!({ "accountId": account_id, "verificationId": verification_id, "success": false, "error": "cancelled" }),
    );
    state.runtime.remove_matrix_verification(account_id, verification_id);
    Ok(())
}

/// Makes `sas` what this flow is about, and says so. A code that was drawn for
/// the same flow is put away: the other end has chosen emoji over it.
fn take_up_sas(state: &AppState, account_id: &str, v: &mut ActiveVerification, sas: Sas) {
    v.sas = Some(sas.clone());
    v.qr = None;
    v.qr_state = None;
    state.runtime.modify_matrix_verification(account_id, &v.flow_id, |v| {
        v.sas = Some(sas);
        v.qr = None;
        v.qr_state = None;
    });
    state.events.emit("matrixVerificationStatus", status_event(v, "started"));
}

/// The other end's emoji comparison, where it is the one the library kept and
/// ours is still an unanswered proposal.
///
/// Only then. A comparison that has gone any further - above all one whose
/// emoji are on screen - is never exchanged for another (RUSTSEC-2026-0700 is
/// that mistake in the library).
fn theirs_instead(v: &ActiveVerification) -> Option<Sas> {
    let ours = v.sas.as_ref()?;
    if v.emoji_emitted || !matches!(ours.state(), SasState::Created { .. }) {
        return None;
    }
    let VerificationRequestState::Transitioned { verification, .. } = v.request.state() else { return None };
    let kept = *verification.sas_v1()?;
    matches!(kept.state(), SasState::Started { .. }).then_some(kept)
}

/// Called once per sync iteration (see mod.rs's run_sync, right after
/// crypto::receive_sync_changes) to notice everything the *other* session
/// produced since the last tick: a brand-new incoming request, the other
/// side becoming ready (upgrading our own request to SAS, if we're the one
/// who started it), the SAS keys being exchanged (time to show emoji), or
/// the flow finishing/being cancelled from the other end.
pub async fn tick(state: &AppState, account_id: &str, session: &CryptoSession, own_user_id: &UserId, homeserver_url: &str, access_token: &str) {
    let tracked: Vec<ActiveVerification> = state
        .runtime
        .matrix_verification_ids_for_account(account_id)
        .iter()
        .filter_map(|id| state.runtime.get_matrix_verification(account_id, id))
        .collect();
    let known: std::collections::HashSet<&str> = tracked.iter().map(|v| v.flow_id.as_str()).collect();
    // One at a time. A request that arrives while a check is on screen waits:
    // surfacing it would put somebody else's verification in front of the one
    // being compared. It stays with the machine, and is found here again as
    // soon as this one is over.
    let busy = tracked.iter().any(ActiveVerification::under_way);
    // Our own other sessions, and anybody who has sent verification traffic
    // into a room we share. The machine is asked one user at a time, so
    // asking only about ourselves - which is what this did - meant a request
    // from another person was never even looked for.
    let mut whose: Vec<ruma_common::OwnedUserId> = vec![own_user_id.to_owned()];
    for peer in state.runtime.matrix_verification_peers(account_id) {
        if let Ok(user_id) = UserId::parse(&peer) {
            whose.push(user_id);
        }
    }
    for request in whose.iter().flat_map(|user| session.machine.get_verification_requests(user)) {
        // Only one that is still being asked: not ours, not one that is over,
        // and not one another of our sessions has taken.
        if busy || request.we_started() || request.is_done() || request.is_cancelled() || request.is_passive() {
            continue;
        }
        if known.contains(request.flow_id().as_str()) {
            continue;
        }
        let other_device = request.other_device_id().map(|d| d.to_string()).unwrap_or_default();
        let v = ActiveVerification::new(account_id, request);
        let flow_id = v.flow_id.clone();
        state.events.emit(
            "matrixVerificationIncoming",
            serde_json::json!({
                "accountId": account_id,
                "verificationId": flow_id,
                "fromDevice": other_device,
                "fromUser": v.request.other_user().as_str(),
                "isSelf": v.request.other_user() == v.request.own_user_id(),
            }),
        );
        state.runtime.insert_matrix_verification(account_id, &flow_id, v);
    }

    for id in state.runtime.matrix_verification_ids_for_account(account_id) {
        let Some(mut v) = state.runtime.get_matrix_verification(account_id, &id) else { continue };

        if v.sas.is_none() && v.request.we_started() && v.request.is_ready() {
            // We're the side that requested verification, and the other
            // device is now ready - upgrade to SAS ourselves and send the
            // resulting `m.key.verification.start` to-device event.
            match v.request.start_sas().await {
                Ok(Some((sas, outgoing))) => {
                    if let Err(e) = session.send_verification_request(homeserver_url, access_token, outgoing).await {
                        tracing::warn!("matrix verification[{id}]: sending SAS start failed: {e:#}");
                    }
                    take_up_sas(state, account_id, &mut v, sas);
                }
                Ok(None) => {}
                // The library refuses when what this session holds and the
                // identity the server publishes do not go together. It will
                // refuse again on every sync, so this one is over.
                Err(e) => {
                    tracing::warn!("matrix verification[{id}]: start_sas failed: {e:#}");
                    if let Some(outgoing) = v.request.cancel() {
                        let _ = session.send_verification_request(homeserver_url, access_token, outgoing).await;
                    }
                    state.events.emit(
                        "matrixVerificationResult",
                        serde_json::json!({ "accountId": account_id, "verificationId": id, "success": false, "error": "this session's signing keys do not match the ones your account publishes" }),
                    );
                    state.runtime.remove_matrix_verification(account_id, &id);
                    continue;
                }
            }
        } else if v.sas.is_none() {
            // Usually we're the side that received the request - or ours was
            // answered with "ready" and a `start` in one go, before this
            // could send its own. The other device's
            // `start` event (sent by the branch above) is processed
            // automatically by receive_sync_changes - the request's own
            // state has already transitioned - but the SAS proposal itself
            // still needs an explicit accept() (a separate step from the
            // request-level accept() in respond_to_request above) before
            // key exchange proceeds and emoji become available. Auto-accept
            // immediately here rather than exposing this as a second user
            // decision - real clients don't ask "accept this verification
            // method" separately from "verify this device", only the
            // eventual emoji match/no-match is a real user choice.
            if let VerificationRequestState::Transitioned { verification, .. } = v.request.state() {
                // A scan, rather than emoji. The other device read the code
                // this one showed and is now waiting to be told that it
                // showed a tick - which is a question for the person holding
                // both, not something to answer on their behalf.
                if let Some(qr) = verification.clone().qr_v1() {
                    let qr = (*qr).clone();
                    // Named for what the person has to do about it, not for
                    // the crate's internal state: "showing" is a code on
                    // screen waiting to be read, "scanned" is the one moment
                    // there is a question to answer, and "confirmed" is
                    // waiting on the far end.
                    let named = match qr.state() {
                        matrix_sdk_crypto::QrVerificationState::Started => "showing",
                        matrix_sdk_crypto::QrVerificationState::Scanned => "scanned",
                        matrix_sdk_crypto::QrVerificationState::Confirmed => "confirmed",
                        matrix_sdk_crypto::QrVerificationState::Reciprocated => "reciprocated",
                        matrix_sdk_crypto::QrVerificationState::Done { .. } => "done",
                        matrix_sdk_crypto::QrVerificationState::Cancelled(_) => "cancelled",
                    };
                    let changed = v.qr_state.as_deref() != Some(named);
                    v.qr = Some(qr.clone());
                    v.qr_state = Some(named.to_string());
                    let (qr_now, state_now) = (v.qr.clone(), v.qr_state.clone());
                    state.runtime.modify_matrix_verification(account_id, &id, |v| {
                        v.qr = qr_now;
                        v.qr_state = state_now;
                    });
                    if changed {
                        tracing::info!("matrix verification[{id}]: QR flow is {named}");
                        // Answered here rather than asked about. The spec has
                        // the side that showed the code confirm that the
                        // other device reported success, and Element asks -
                        // but the scan already proves the scanner held this
                        // screen's code, and a second dialog on top of a
                        // gesture somebody has just performed reads as the
                        // client not believing them. So it is confirmed as
                        // soon as the scan lands.
                        if named == "scanned" {
                            match qr.confirm_scanning() {
                                Some(outgoing) => {
                                    if let Err(e) = session
                                        .send_verification_request(homeserver_url, access_token, outgoing)
                                        .await
                                    {
                                        tracing::warn!("matrix verification[{id}]: confirming the scan failed: {e:#}");
                                    }
                                    session.process_outgoing_requests(homeserver_url, access_token).await;
                                }
                                None => tracing::warn!("matrix verification[{id}]: a scan arrived that could not be confirmed"),
                            }
                        }
                        match named {
                            "done" => {
                                if let Err(e) = session.machine.query_missing_secrets_from_other_sessions().await {
                                    tracing::warn!("matrix: could not ask for the cross-signing keys: {e}");
                                }
                                state.events.emit(
                                    "matrixVerificationResult",
                                    serde_json::json!({ "accountId": account_id, "verificationId": id, "success": true }),
                                );
                                state.runtime.remove_matrix_verification(account_id, &id);
                                continue;
                            }
                            "cancelled" => {
                                state.events.emit(
                                    "matrixVerificationResult",
                                    serde_json::json!({ "accountId": account_id, "verificationId": id, "success": false, "error": "the other device cancelled" }),
                                );
                                state.runtime.remove_matrix_verification(account_id, &id);
                                continue;
                            }
                            _ => state.events.emit("matrixVerificationStatus", status_event(&v, named)),
                        }
                    }
                    continue;
                }
                if let Some(sas) = verification.sas_v1() {
                    let sas = *sas;
                    if let Some(outgoing) = sas.accept() {
                        if let Err(e) = session.send_verification_request(homeserver_url, access_token, outgoing).await {
                            tracing::warn!("matrix verification[{id}]: sending SAS accept failed: {e:#}");
                        }
                    }
                    take_up_sas(state, account_id, &mut v, sas);
                }
            }
        } else if let Some(sas) = theirs_instead(&v) {
            // Both ends said "emoji" at once, and the library settled on
            // theirs. Ours will never be answered.
            if let Some(outgoing) = sas.accept() {
                if let Err(e) = session.send_verification_request(homeserver_url, access_token, outgoing).await {
                    tracing::warn!("matrix verification[{id}]: sending SAS accept failed: {e:#}");
                }
            }
            take_up_sas(state, account_id, &mut v, sas);
        }

        // A scan that is finished. The request itself says so once the other
        // side's "done" is in - it is no longer "transitioned" then, so the
        // branch above does not see the last step.
        if v.request.is_done() && v.sas.is_none() {
            if let Err(e) = session.machine.query_missing_secrets_from_other_sessions().await {
                tracing::warn!("matrix: could not ask for the cross-signing keys: {e}");
            }
            state.events.emit(
                "matrixVerificationResult",
                serde_json::json!({ "accountId": account_id, "verificationId": id, "success": true }),
            );
            state.runtime.remove_matrix_verification(account_id, &id);
            continue;
        }

        if v.request.is_cancelled() && v.sas.is_none() {
            let reason = v.request.cancel_info().map(|c| c.reason().to_string()).unwrap_or_default();
            state.events.emit(
                "matrixVerificationResult",
                serde_json::json!({ "accountId": account_id, "verificationId": id, "success": false, "error": reason }),
            );
            state.runtime.remove_matrix_verification(account_id, &id);
            continue;
        }

        if let Some(sas) = v.sas.clone() {
            match sas.state() {
                SasState::KeysExchanged { .. } if !v.emoji_emitted => {
                    if let Some(emoji) = sas.emoji() {
                        let emoji_json: Vec<serde_json::Value> =
                            emoji.iter().map(|e| serde_json::json!({ "symbol": e.symbol, "description": e.description })).collect();
                        // Marked before they are shown, so an answer cannot
                        // get here first.
                        state.runtime.modify_matrix_verification(account_id, &id, |v| v.emoji_emitted = true);
                        // Whose they are goes with them: a window should not
                        // have to remember that from an earlier event.
                        let mut event = status_event(&v, "emoji");
                        event["emoji"] = emoji_json.into();
                        state.events.emit("matrixVerificationEmoji", event);
                    }
                }
                SasState::Done { .. } => {
                    state.events.emit(
                        "matrixVerificationResult",
                        serde_json::json!({ "accountId": account_id, "verificationId": id, "success": true }),
                    );
                    state.runtime.remove_matrix_verification(account_id, &id);
                }
                SasState::Cancelled(info) => {
                    state.events.emit(
                        "matrixVerificationResult",
                        serde_json::json!({ "accountId": account_id, "verificationId": id, "success": false, "error": info.reason() }),
                    );
                    state.runtime.remove_matrix_verification(account_id, &id);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::MatrixAccountConfig;
    use std::time::Duration;

    struct TestDevice {
        state: AppState,
        account_id: String,
        device_id: String,
        sync_task: tokio::task::JoinHandle<()>,
    }

    /// Logs in fresh (a real `/login` call, not a stored session - so this
    /// always creates a genuinely new device_id/access_token server-side)
    /// and opens its own crypto store under this test's own temp dir, then
    /// drives a minimal sync loop against the real homeserver: just enough
    /// to exercise receive_sync_changes/process_outgoing_requests/tick,
    /// without the rest of run_sync's message/room handling this test
    /// doesn't need.
    ///
    /// Deliberately does NOT call backend::matrix::spawn - that opens its
    /// crypto store under the real `~/.config/nobilis` (see mod.rs's
    /// config_dir()), keyed only by account_id, which is just `matrix:
    /// <user_id>` (see accounts.rs's MatrixAccountConfig::account_id) -
    /// no device_id component. Two sessions of the *same* real account
    /// would therefore collide on the exact same on-disk store, which
    /// defeats the entire point of this test (two genuinely independent
    /// devices, each with their own Olm identity) - so each test device
    /// gets its own store under its own temp dir instead.
    async fn spawn_test_device(homeserver: &str, username: &str, password: &str, tag: &str) -> TestDevice {
        spawn_device(homeserver, username, password, tag, true).await
    }

    /// `drives` false leaves verifications to the test: a phone with a camera, which moho is not.
    async fn spawn_device(homeserver: &str, username: &str, password: &str, tag: &str, drives: bool) -> TestDevice {
        let login = super::super::auth::login(homeserver, username, password, None).await.expect("login failed");
        let data_dir = std::env::temp_dir().join(format!("nobilis-matrix-verify-probe-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();
        let state = AppState {
            store: Arc::new(crate::store::Store::open(&data_dir.join("scrollback.db")).expect("opening store")),
            accounts: Arc::new(crate::accounts::AccountStore::open(data_dir.join("accounts.toml")).expect("opening accounts")),
            events: crate::events::EventBus::new(),
            runtime: Arc::new(crate::runtime::Runtime::new()),
            tor: Arc::new(crate::net::tor::TorManager::new(&data_dir)),
            shutdown: Arc::new(tokio::sync::Notify::new()),
            voice: Arc::new(crate::backend::discord::voice::VoiceState::new()),
            voice_prefs: Arc::new(crate::audio::VoicePrefsStore::open(data_dir.join("voice.toml"))),
            dcc_prefs: Arc::new(crate::backend::irc::dcc::DccPrefsStore::open(data_dir.join("dcc.toml"))),
            irc_sts: Arc::new(crate::backend::irc::sts::StsStore::open(data_dir.join("irc-sts.toml"))),
            highlights: Arc::new(crate::highlights::HighlightStore::open(data_dir.join("highlights.toml"))),
            ignores: Arc::new(crate::ignores::IgnoreStore::open(data_dir.join("ignores.toml"))),
            notify_levels: Arc::new(crate::notify::NotifyStore::open(data_dir.join("notify.toml"))),
        };
        let config = MatrixAccountConfig {
            use_tor: false,
            strict_route: false,
            homeserver_url: homeserver.to_string(),
            user_id: login.user_id.clone(),
            password: password.to_string(),
            access_token: login.access_token.clone(),
            device_id: login.device_id.clone(),
            next_batch: None,
            used_sliding_sync: false,
            oauth_refresh_token: String::new(),
        oauth_client_id: String::new(),
        prefer_sliding_sync: false,
            dehydration_enabled: false,
            display_name: None,
            rtc_focus_url: None,
        };
        let saved = state.accounts.add_matrix(config).expect("add_matrix failed");
        let account_id = saved.account_id();

        let user_id = UserId::parse(&login.user_id).expect("invalid user_id");
        let device_id_ruma = <&DeviceId>::from(login.device_id.as_str());
        let session = Arc::new(CryptoSession::open(&data_dir, &account_id, &user_id, device_id_ruma).await.expect("opening crypto store"));
        state.runtime.set_matrix_machine(&account_id, session.clone());

        let sync_state = state.clone();
        let sync_account_id = account_id.clone();
        let sync_user_id = user_id.clone();
        let sync_homeserver = homeserver.to_string();
        let sync_token = login.access_token.clone();
        let tag = tag.to_string();
        let sync_task = tokio::spawn(async move {
            let mut since: Option<String> = None;
            loop {
                session.process_outgoing_requests(&sync_homeserver, &sync_token).await;
                let mut url = format!("{}/_matrix/client/v3/sync?timeout=3000&set_presence=online", sync_homeserver.trim_end_matches('/'));
                if let Some(s) = &since {
                    url.push_str("&since=");
                    url.push_str(&url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>());
                }
                let resp = match super::super::http::get_json(&url, &sync_token).await {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("[{tag}] sync error: {e:#}");
                        continue;
                    }
                };
                super::super::crypto::receive_sync_changes(&session, &resp).await;
                session.process_outgoing_requests(&sync_homeserver, &sync_token).await;
                if drives {
                    tick(&sync_state, &sync_account_id, &session, &sync_user_id, &sync_homeserver, &sync_token).await;
                }
                if let Some(nb) = resp["next_batch"].as_str() {
                    since = Some(nb.to_string());
                }
            }
        });

        TestDevice { state, account_id, device_id: login.device_id, sync_task }
    }

    /// Waits until `target_device_id` specifically shows up in
    /// list_own_devices - not just "any" other device. A real account
    /// this test has been run against before (including a prior failed
    /// run that panicked before reaching its own logout cleanup) can have
    /// other leftover sessions besides the two this run just created, so
    /// picking "first" from the list isn't reliable - it's what produced
    /// this test's first failure (both sides picked the same stale
    /// leftover device instead of each other).
    async fn wait_for_device(state: &AppState, account_id: &str, target_device_id: &str) -> String {
        for _ in 0..60 {
            if let Ok(devices) = list_own_devices(state, account_id).await {
                if devices.iter().any(|d| d["deviceId"].as_str() == Some(target_device_id)) {
                    return target_device_id.to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        panic!("device {target_device_id} never became visible within 30s");
    }

    async fn wait_for_emoji(state: &AppState, account_id: &str, verification_id: &str) -> Option<Sas> {
        for _ in 0..60 {
            if let Some(v) = state.runtime.get_matrix_verification(account_id, verification_id) {
                if let Some(sas) = v.sas {
                    if sas.emoji().is_some() {
                        return Some(sas);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        None
    }

    /// Two genuinely independent logins of the same real account (two
    /// separate OlmMachines/crypto stores - see spawn_test_device's own
    /// doc comment on why production spawn() can't be reused here) drive
    /// a full SAS verification round-trip against each other end to end,
    /// confirming both sides land on the exact same 7-emoji sequence, then
    /// that both sides consider the other's device verified afterward -
    /// the real proof, not just that the RPC-equivalent calls returned Ok.
    ///
    ///   MATRIX_USERNAME=... MATRIX_PASSWORD=... \
    ///     cargo test --release -- --ignored --nocapture matrix_verification_probe
    #[tokio::test]
    #[ignore]
    async fn matrix_verification_probe() {
        let Ok(username) = std::env::var("MATRIX_USERNAME") else {
            println!("MATRIX_USERNAME not set, skipping");
            return;
        };
        let Ok(password) = std::env::var("MATRIX_PASSWORD") else {
            println!("MATRIX_PASSWORD not set, skipping");
            return;
        };
        let homeserver = std::env::var("MATRIX_HOMESERVER").unwrap_or_else(|_| "https://matrix.org".to_string());
        crate::tls::install_ring_default();

        let a = spawn_test_device(&homeserver, &username, &password, "a").await;
        let b = spawn_test_device(&homeserver, &username, &password, "b").await;
        println!("account A: {}\naccount B: {}", a.account_id, b.account_id);

        let own_user_id = UserId::parse(&a.state.accounts.get_matrix(&a.account_id).unwrap().user_id).unwrap();
        let session_a = a.state.runtime.get_matrix_machine(&a.account_id).unwrap();
        let session_b = b.state.runtime.get_matrix_machine(&b.account_id).unwrap();

        // Ordinarily a device starts tracking (and querying keys for) its
        // own user id as a side effect of sending into a room it's a
        // member of (see crypto.rs's ensure_keys_shared) - this test never
        // sends a message, so it's done explicitly here instead.
        session_a.machine.update_tracked_users(std::iter::once(own_user_id.as_ref())).await.expect("update_tracked_users A");
        session_b.machine.update_tracked_users(std::iter::once(own_user_id.as_ref())).await.expect("update_tracked_users B");

        let device_b_id = wait_for_device(&a.state, &a.account_id, &b.device_id).await;
        let device_a_id = wait_for_device(&b.state, &b.account_id, &a.device_id).await;
        println!("A sees B's device: {device_b_id}\nB sees A's device: {device_a_id}");

        let verification_id = start_verification(&a.state, &a.account_id, None, &device_b_id).await.expect("start_verification");
        println!("A started verification {verification_id}");

        let mut b_saw_request = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if b.state.runtime.get_matrix_verification(&b.account_id, &verification_id).is_some() {
                b_saw_request = true;
                break;
            }
        }
        assert!(b_saw_request, "B never saw the incoming verification request within 30s");

        respond_to_request(&b.state, &b.account_id, &verification_id, true).await.expect("respond_to_request");
        println!("B accepted");

        let sas_a = wait_for_emoji(&a.state, &a.account_id, &verification_id).await.expect("A never reached the emoji stage within 30s");
        let sas_b = wait_for_emoji(&b.state, &b.account_id, &verification_id).await.expect("B never reached the emoji stage within 30s");

        let emoji_a: Vec<&str> = sas_a.emoji().unwrap().iter().map(|e| e.symbol).collect();
        let emoji_b: Vec<&str> = sas_b.emoji().unwrap().iter().map(|e| e.symbol).collect();
        assert_eq!(emoji_a, emoji_b, "independently-computed emoji sequences did not match");
        println!("emoji match confirmed: {emoji_a:?}");

        confirm_sas(&a.state, &a.account_id, &verification_id, true).await.expect("confirm A");
        confirm_sas(&b.state, &b.account_id, &verification_id, true).await.expect("confirm B");

        let mut a_done = false;
        let mut b_done = false;
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            a_done = a_done || a.state.runtime.get_matrix_verification(&a.account_id, &verification_id).is_none();
            b_done = b_done || b.state.runtime.get_matrix_verification(&b.account_id, &verification_id).is_none();
            if a_done && b_done {
                break;
            }
        }
        assert!(a_done && b_done, "verification never completed on both sides within 30s");

        let device_id_b_ruma = <&DeviceId>::from(device_b_id.as_str());
        let device_id_a_ruma = <&DeviceId>::from(device_a_id.as_str());
        let device_b_from_a =
            session_a.machine.get_device(&own_user_id, device_id_b_ruma, None).await.expect("get_device").expect("device B not found from A");
        let device_a_from_b =
            session_b.machine.get_device(&own_user_id, device_id_a_ruma, None).await.expect("get_device").expect("device A not found from B");
        assert!(device_b_from_a.is_verified(), "A does not consider B's device verified after SAS confirm");
        assert!(device_a_from_b.is_verified(), "B does not consider A's device verified after SAS confirm");
        println!("mutual device verification confirmed.");

        a.sync_task.abort();
        b.sync_task.abort();

        // This test logs into a real account twice, each a genuine new
        // device server-side (see spawn_test_device's own doc comment) -
        // clean those up rather than leaving two permanent extra sessions
        // on the real account this test happened to be run against.
        logout(&a.state, &a.account_id).await;
        logout(&b.state, &b.account_id).await;
    }

    async fn until<F: std::future::Future<Output = bool>>(what: &str, mut is_so: impl FnMut() -> F) {
        for _ in 0..120 {
            if is_so().await {
                println!("  {what}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("not within 30s: {what}");
    }

    /// The whole of what a person does with one account on several sessions, against a real homeserver: signing keys
    /// made on the first, the second verified by emoji and given the keys, the third by showing its code to the first,
    /// and the first by showing its code to the third.
    ///
    /// For an account made for the purpose, on a server of one's own - it publishes signing keys for it.
    ///
    ///   MATRIX_HOMESERVER=http://127.0.0.1:8008 MATRIX_USERNAME=... MATRIX_PASSWORD=... \
    ///     cargo test --release -- --ignored --nocapture matrix_sessions_probe
    #[tokio::test]
    #[ignore]
    async fn matrix_sessions_probe() {
        let (Ok(homeserver), Ok(username), Ok(password)) = (std::env::var("MATRIX_HOMESERVER"), std::env::var("MATRIX_USERNAME"), std::env::var("MATRIX_PASSWORD")) else {
            println!("MATRIX_HOMESERVER, MATRIX_USERNAME and MATRIX_PASSWORD not set, skipping");
            return;
        };
        crate::tls::install_ring_default();
        let machine = |d: &TestDevice| d.state.runtime.get_matrix_machine(&d.account_id).unwrap();
        let a = spawn_test_device(&homeserver, &username, &password, "sessions-a").await;
        let me = UserId::parse(&a.state.accounts.get_matrix(&a.account_id).unwrap().user_id).unwrap();
        let track = |d: &TestDevice| {
            let (session, me) = (machine(d), me.clone());
            async move { session.machine.update_tracked_users([&*me]).await.unwrap() }
        };
        let trusts_itself = |d: &TestDevice| {
            let (session, me) = (machine(d), me.clone());
            async move { session.machine.get_identity(&me, None).await.unwrap().is_some_and(|i| i.is_verified()) }
        };
        let trusts = |d: &TestDevice, other: &TestDevice| {
            let (session, me, other) = (machine(d), me.clone(), other.device_id.clone());
            async move { session.machine.get_device(&me, other.as_str().into(), None).await.unwrap().is_some_and(|d| d.is_cross_signing_trusted()) }
        };
        let holds_keys = |d: &TestDevice| {
            let session = machine(d);
            async move { session.cross_signing_status().await.is_complete() }
        };

        track(&a).await;
        bootstrap_cross_signing(&a.state, &a.account_id, &password).await.expect("publishing signing keys");
        until("A trusts its own identity", || trusts_itself(&a)).await;

        println!("B, by emoji");
        let b = spawn_test_device(&homeserver, &username, &password, "sessions-b").await;
        track(&b).await;
        wait_for_device(&a.state, &a.account_id, &b.device_id).await;
        wait_for_device(&b.state, &b.account_id, &a.device_id).await;
        assert!(!trusts_itself(&b).await, "B trusts the identity before anything vouched for it");
        let id = start_verification(&b.state, &b.account_id, None, &a.device_id).await.unwrap();
        until("A was asked", || async { a.state.runtime.get_matrix_verification(&a.account_id, &id).is_some() }).await;
        respond_to_request(&a.state, &a.account_id, &id, true).await.unwrap();
        let sas_a = wait_for_emoji(&a.state, &a.account_id, &id).await.expect("emoji on A");
        let sas_b = wait_for_emoji(&b.state, &b.account_id, &id).await.expect("emoji on B");
        assert_eq!(sas_a.emoji().unwrap().map(|e| e.symbol), sas_b.emoji().unwrap().map(|e| e.symbol));
        until("both were shown them", || async {
            [&a, &b].iter().all(|d| d.state.runtime.get_matrix_verification(&d.account_id, &id).is_some_and(|v| v.emoji_emitted))
        })
        .await;
        confirm_sas(&a.state, &a.account_id, &id, true).await.unwrap();
        confirm_sas(&b.state, &b.account_id, &id, true).await.unwrap();
        until("both are finished", || async {
            [&a, &b].iter().all(|d| d.state.runtime.get_matrix_verification(&d.account_id, &id).is_none())
        })
        .await;
        until("B trusts the identity", || trusts_itself(&b)).await;
        until("A trusts B", || trusts(&a, &b)).await;
        until("B was given the signing keys", || holds_keys(&b)).await;

        println!("C, by code: it shows, and then it scans");
        let c = spawn_test_device(&homeserver, &username, &password, "sessions-c").await;
        let phone = spawn_device(&homeserver, &username, &password, "sessions-phone", false).await;
        for d in [&c, &phone] {
            track(d).await;
        }
        for (d, other) in [(&a, &phone), (&phone, &a), (&c, &phone), (&phone, &c)] {
            wait_for_device(&d.state, &d.account_id, &other.device_id).await;
        }
        // A shows and the phone, which holds nothing yet, scans; then C, which holds nothing, shows, and the phone vouches.
        for (shows, mode) in [(&a, 1u8), (&c, 2u8)] {
            use ruma_events::key::verification::VerificationMethod::{QrCodeScanV1, ReciprocateV1};
            let session = machine(&phone);
            let token = phone.state.accounts.get_matrix(&phone.account_id).unwrap().access_token;
            let device = session.machine.get_device(&me, shows.device_id.as_str().into(), None).await.unwrap().unwrap();
            let (request, outgoing) = device.request_verification_with_methods(vec![QrCodeScanV1, ReciprocateV1]);
            session.send_verification_request(&homeserver, &token, outgoing).await.unwrap();
            let id = request.flow_id().as_str().to_string();
            until("it was asked", || async { shows.state.runtime.get_matrix_verification(&shows.account_id, &id).is_some() }).await;
            respond_to_request(&shows.state, &shows.account_id, &id, true).await.unwrap();
            until("the phone may scan", || async { request.is_ready() }).await;
            qr_code(&shows.state, &shows.account_id, &id).await.unwrap().expect("a code");
            let payload = shows.state.runtime.get_matrix_verification(&shows.account_id, &id).unwrap().qr.unwrap().to_bytes().unwrap();
            assert_eq!(payload[7], mode);
            let scan = matrix_sdk_crypto::matrix_sdk_qrcode::QrVerificationData::from_bytes(payload).unwrap();
            let qr = request.scan_qr_code(scan).await.unwrap().unwrap();
            session.send_verification_request(&homeserver, &token, qr.reciprocate().unwrap()).await.unwrap();
            until("the scan is done on the phone", || async { qr.is_done() }).await;
            until("and where the code was", || async { shows.state.runtime.get_matrix_verification(&shows.account_id, &id).is_none() }).await;
            until("they trust the identity", || async { trusts_itself(&phone).await && trusts_itself(shows).await }).await;
            until("and each other", || async { trusts(&phone, shows).await && trusts(shows, &phone).await }).await;
            until("the phone holds the keys", || holds_keys(&phone)).await;
        }
        until("C was given the signing keys", || holds_keys(&c)).await;

        for d in [&a, &b, &c, &phone] {
            d.sync_task.abort();
            logout(&d.state, &d.account_id).await;
        }
    }

    async fn logout(state: &AppState, account_id: &str) {
        let Some(config) = state.accounts.get_matrix(account_id) else { return };
        let url = format!("{}/_matrix/client/v3/logout", config.homeserver_url.trim_end_matches('/'));
        if let Err(e) = super::super::http::post_json(&url, Some(&config.access_token), serde_json::json!({})).await {
            eprintln!("warning: failed to log out test session for {account_id}: {e:#}");
        }
    }
}
