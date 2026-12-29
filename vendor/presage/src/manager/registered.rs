use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::TimeZone;
use futures::{future, AsyncReadExt, Stream, StreamExt};
use libsignal_service::prelude::SessionStoreExt;
use libsignal_service::protocol::{ProtocolAddress, SessionStore};
use libsignal_service::provisioning::ProvisioningSecrets;
use libsignal_service::{
    attachment_cipher::decrypt_in_place,
    cipher,
    configuration::{ServiceConfiguration, SignalServers},
    content::{Content, ContentBody, Metadata},
    encrypt_device_name,
    groups_v2::{decrypt_group, GroupsManager, InMemoryCredentialsCache},
    messagepipe::{Acknowledgement, Incoming, MessagePipe, ServiceCredentials},
    prelude::{phonenumber::PhoneNumber, MessageSenderError, ProtobufMessage, Uuid},
    profile_cipher::ProfileCipher,
    proto::{
        data_message::Delete,
        sync_message::{
            self, sticker_pack_operation, Content as SyncContent, StickerPackOperation,
        },
        AttachmentPointer, DataMessage, EditMessage, GroupContextV2, NullMessage, SyncMessage,
        Verified,
    },
    protocol::{
        Aci, DeviceId, IdentityKeyStore, SenderCertificate, ServiceId, ServiceIdKind, Username,
    },
    provisioning::ProvisioningError,
    push_service::{PushService, ServiceIds, DEFAULT_DEVICE_ID},
    receiver::MessageReceiver,
    sender::{AttachmentSpec, AttachmentUploadError},
    sticker_cipher::derive_key,
    unidentified_access::UnidentifiedAccess,
    utils::TryIntoE164,
    websocket::{
        self,
        account::{AccountAttributes, DeviceCapabilities, DeviceInfo, WhoAmIResponse},
        calling::TurnServer,
        SignalWebSocket,
    },
    zkgroup::{
        groups::{GroupMasterKey, GroupSecretParams},
        profiles::ProfileKey,
        GroupMasterKeyBytes,
    },
    AccountManager, Profile, ServiceIdExt,
};
use libsignal_service::{
    libsignal_account_keys::AccountEntropyPool, proto::addressable_message::Author,
};
use rand::rng;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::sync::Mutex;
use tracing::{debug, error, info, trace, warn};
use url::Url;

use crate::model::contacts::Contact;
use crate::model::previews;
use crate::serde::serde_profile_key;
use crate::store::{ContentsStore, Sticker, StickerPack, StickerPackManifest, Store, Thread};
use crate::{model::groups::Group, AvatarBytes, Error, Manager};
use libsignal_service::master_key::StorageServiceKey;
use libsignal_service::proto::{manifest_record, storage_record};
use libsignal_service::StorageService;

pub use crate::model::messages::Received;

type ServiceCipher<S> = cipher::ServiceCipher<S>;
type MessageSender<S> = libsignal_service::prelude::MessageSender<S>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrationType {
    Primary,
    Secondary,
}

/// Manager state when the client is registered and can send and receive messages from Signal
#[derive(Clone)]
pub struct Registered {
    pub(crate) identified_push_service: OnceLock<PushService>,
    pub(crate) unidentified_push_service: OnceLock<PushService>,
    pub(crate) identified_websocket: Arc<Mutex<Option<SignalWebSocket<websocket::Identified>>>>,
    pub(crate) unidentified_websocket: Arc<Mutex<Option<SignalWebSocket<websocket::Unidentified>>>>,
    pub(crate) unidentified_sender_certificate: Arc<Mutex<Option<SenderCertificate>>>,
    pub(crate) link_preview_client: OnceLock<reqwest::Client>,

    pub(crate) data: Arc<RegistrationData>,
}

impl fmt::Debug for Registered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registered").finish_non_exhaustive()
    }
}

impl Registered {
    pub(crate) fn with_data(data: RegistrationData) -> Self {
        Self {
            identified_push_service: Default::default(),
            unidentified_push_service: Default::default(),
            identified_websocket: Default::default(),
            unidentified_websocket: Default::default(),
            unidentified_sender_certificate: Default::default(),
            link_preview_client: Default::default(),
            data: Arc::new(data),
        }
    }

    fn servers(&self) -> SignalServers {
        self.data.signal_servers
    }

    fn service_configuration(&self) -> ServiceConfiguration {
        self.servers().into()
    }

    pub fn device_id(&self) -> DeviceId {
        self.data
            .device_id
            .and_then(|d| d.try_into().ok())
            .unwrap_or(*DEFAULT_DEVICE_ID)
    }

    pub(crate) fn identified_push_service(&self) -> PushService {
        self.identified_push_service
            .get_or_init(|| {
                PushService::new(self.servers(), Some(self.credentials()), crate::USER_AGENT)
            })
            .clone()
    }

    pub(crate) fn credentials(&self) -> ServiceCredentials {
        ServiceCredentials {
            aci: Some(self.data.service_ids.aci),
            pni: Some(self.data.service_ids.pni),
            phonenumber: (&self.data.phone_number)
                .try_into_e164()
                .expect("valid phone number"),
            password: Some(self.data.password.clone()),
            device_id: self.data.device_id.and_then(|d| d.try_into().ok()),
        }
    }
}

/// Registration data like device name, and credentials to connect to Signal
#[derive(Serialize, Deserialize, Clone)]
pub struct RegistrationData {
    pub signal_servers: SignalServers,
    pub device_name: Option<String>,
    pub phone_number: PhoneNumber,
    #[serde(flatten)]
    pub service_ids: ServiceIds,
    pub(crate) password: String,
    pub device_id: Option<u32>,
    pub registration_id: u32,
    #[serde(default)]
    pub pni_registration_id: Option<u32>,
    #[serde(with = "serde_profile_key")]
    pub(crate) profile_key: ProfileKey,
    /// Decrypts the link-time message history archive. Single-use, so not persisted.
    #[serde(skip)]
    pub(crate) ephemeral_backup_key: Option<[u8; 32]>,
}

impl RegistrationData {
    /// Our own profile key
    pub fn profile_key(&self) -> ProfileKey {
        self.profile_key
    }

    /// The name of the device (if linked as secondary)
    pub fn device_name(&self) -> Option<&str> {
        self.device_name.as_deref()
    }

    /// Set right after [`Manager::link_secondary_device`][crate::Manager::link_secondary_device]
    /// if the primary device offered to transfer message history.
    pub fn ephemeral_backup_key(&self) -> Option<[u8; 32]> {
        self.ephemeral_backup_key
    }
}

impl<S: Store> Manager<S, Registered> {
    /// Loads a previously registered account from the implemented [Store].
    ///
    /// Returns a instance of [Manager] you can use to send & receive messages.
    pub async fn load_registered(store: S) -> Result<Self, Error<S::Error>> {
        let registration_data = store
            .load_registration_data()
            .await?
            .ok_or(Error::NotYetRegisteredError)?;

        let registered = Registered::with_data(registration_data);

        if let Some(sender_certificate) = store.sender_certificate().await? {
            registered
                .unidentified_sender_certificate
                .lock()
                .await
                .replace(sender_certificate);
        }

        Ok(Self {
            store,
            state: registered,
        })
    }

    /// Returns a handle to the [Store] implementation.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// Returns a handle on the [RegistrationData].
    pub fn registration_data(&self) -> &RegistrationData {
        &self.state.data
    }

    /// Returns a clone of a cached push service (with credentials).
    ///
    /// If no service is yet cached, it will create and cache one.
    fn identified_push_service(&self) -> PushService {
        self.state.identified_push_service()
    }

    /// Returns a clone of a cached push service (without credentials).
    ///
    /// If no service is yet cached, it will create and cache one.
    fn unidentified_push_service(&self) -> PushService {
        self.state
            .unidentified_push_service
            .get_or_init(|| PushService::new(self.state.servers(), None, crate::USER_AGENT))
            .clone()
    }

    /// Returns the current identified websocket, or creates a new one
    ///
    /// A new one is created if the current websocket is closed, or if there is none yet.
    async fn identified_websocket(
        &self,
        require_unused: bool,
    ) -> Result<SignalWebSocket<websocket::Identified>, Error<S::Error>> {
        let mut identified_ws = self.state.identified_websocket.lock().await;
        match identified_ws
            .as_ref()
            .filter(|ws| !ws.is_closed())
            .filter(|ws| !(require_unused && ws.is_used()))
        {
            Some(ws) => Ok(ws.clone()),
            None => {
                // moho: stories are shown (see the application's stories view), so the server is told to deliver them.
                let headers = &[("X-Signal-Receive-Stories", "true")];
                let ws = self
                    .identified_push_service()
                    .ws(
                        "/v1/websocket/",
                        "/v1/keepalive",
                        headers,
                        Some(self.credentials()),
                    )
                    .await?;
                identified_ws.replace(ws.clone());
                debug!("initialized identified websocket");

                Ok(ws)
            }
        }
    }

    /// Returns the current unidentified websocket, or creates a new one
    ///
    /// A new one is created if the current websocket is closed, or if there is none yet.
    async fn unidentified_websocket(
        &self,
    ) -> Result<SignalWebSocket<websocket::Unidentified>, Error<S::Error>> {
        let mut unidentified_ws = self.state.unidentified_websocket.lock().await;
        match unidentified_ws.as_ref().filter(|ws| !ws.is_closed()) {
            Some(ws) => Ok(ws.clone()),
            None => {
                let ws = self
                    .unidentified_push_service()
                    .ws("/v1/websocket/", "/v1/keepalive", &[], None)
                    .await?;
                unidentified_ws.replace(ws.clone());
                debug!("initialized unidentified websocket");

                Ok(ws)
            }
        }
    }

    /// Request the primary device to encrypt & send all of its contacts.
    ///
    /// **Note**: If successful, the contacts are not yet received and stored, but will only be
    /// processed when they're received after polling on the
    pub async fn request_contacts(&mut self) -> Result<(), Error<S::Error>> {
        trace!("requesting contacts sync");
        let sync_message = SyncMessage {
            content: Some(SyncContent::Request(sync_message::Request {
                r#type: Some(sync_message::request::Type::Contacts.into()),
            })),
            ..SyncMessage::with_padding(&mut rand::rng())
        };

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64;

        self.send_message(self.state.data.service_ids.aci(), sync_message, timestamp)
            .await?;

        Ok(())
    }

    async fn sender_certificate(&self) -> Result<SenderCertificate, Error<S::Error>> {
        let needs_renewal = |sender_certificate: Option<&SenderCertificate>| -> bool {
            if sender_certificate.is_none() {
                return true;
            }

            let seconds_since_epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("Time went backwards")
                .as_secs();

            if let Some(expiration) = sender_certificate.and_then(|s| s.expiration().ok()) {
                expiration.epoch_millis() / 1000 <= seconds_since_epoch + 600
            } else {
                true
            }
        };

        let mut unidentified_sender_certificate =
            self.state.unidentified_sender_certificate.lock().await;
        if needs_renewal(unidentified_sender_certificate.as_ref()) {
            let sender_certificate = self
                .identified_websocket(false)
                .await?
                .get_uuid_only_sender_certificate()
                .await?;
            self.store
                .save_sender_certificate(&sender_certificate)
                .await?;
            unidentified_sender_certificate.replace(sender_certificate);
        }

        Ok(unidentified_sender_certificate
            .clone()
            .expect("logic error"))
    }

    async fn account_entropy_pool(&self) -> Result<Option<AccountEntropyPool>, Error<S::Error>> {
        let from_store = self.store().fetch_account_entropy_pool().await?;

        if let Some(key) = from_store {
            Ok(Some(key))
        } else if self.registration_type() == RegistrationType::Primary {
            let key = AccountEntropyPool::generate(&mut rand::rng());
            self.store().store_account_entropy_pool(Some(&key)).await?;
            Ok(Some(key))
        } else {
            Ok(None)
        }
    }

    pub async fn submit_recaptcha_challenge(
        &self,
        token: &str,
        captcha: &str,
    ) -> Result<(), Error<S::Error>> {
        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            None,
        );
        account_manager
            .submit_recaptcha_challenge(token, captcha)
            .await?;
        Ok(())
    }

    /// Fetches basic information on the registered device.
    pub async fn whoami(&self) -> Result<WhoAmIResponse, Error<S::Error>> {
        Ok(self.identified_websocket(false).await?.whoami().await?)
    }

    pub fn device_id(&self) -> DeviceId {
        self.state.device_id()
    }

    /// Fetches the profile (name, about, status emoji) of the registered user.
    pub async fn retrieve_profile(&mut self) -> Result<Profile, Error<S::Error>> {
        self.retrieve_profile_by_uuid(self.state.data.service_ids.aci, self.state.data.profile_key)
            .await
    }

    /// Fetches the profile of the provided user by UUID and profile key.
    pub async fn retrieve_profile_by_uuid(
        &mut self,
        aci: impl Into<Aci>,
        profile_key: ProfileKey,
    ) -> Result<Profile, Error<S::Error>> {
        let aci = aci.into();

        // Check if profile is cached.
        // TODO: Create a migration in the store removing all profiles.
        // TODO: Is there some way to know if this is outdated?
        if let Some(profile) = self
            .store
            .profile(aci.into(), profile_key)
            .await
            .ok()
            .flatten()
        {
            return Ok(profile);
        }

        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            Some(profile_key),
        );

        let profile = account_manager.retrieve_profile(aci).await?;

        let _ = self
            .store
            .save_profile(aci.into(), profile_key, profile.clone())
            .await;
        Ok(profile)
    }

    /// Updates the user's profile information.
    pub async fn update_profile(
        &mut self,
        name: libsignal_service::profile_name::ProfileName<String>,
        about: Option<String>,
        emoji: Option<String>,
    ) -> Result<(), Error<S::Error>> {
        let aci = self.state.data.service_ids.aci();
        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            Some(self.state.data.profile_key),
        );

        account_manager
            .upload_versioned_profile_without_avatar::<_, String>(
                aci,
                name,
                about,
                emoji,
                true, // retain_avatar
                &mut rand::rng(),
            )
            .await?;

        // Retrieve and save locally so we have the updated version
        let profile = account_manager.retrieve_profile(aci).await?;
        let _ = self
            .store
            .save_profile(aci.into(), self.state.data.profile_key, profile)
            .await;

        Ok(())
    }

    /// moho: like `update_profile`, with a new profile picture (`Some`) or none (`None`) instead of keeping it.
    pub async fn update_profile_with_picture(
        &mut self,
        name: libsignal_service::profile_name::ProfileName<String>,
        about: Option<String>,
        emoji: Option<String>,
        picture: Option<&[u8]>,
    ) -> Result<(), Error<S::Error>> {
        let aci = self.state.data.service_ids.aci();
        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            Some(self.state.data.profile_key),
        );
        match picture {
            Some(bytes) => {
                account_manager
                    .upload_versioned_profile_with_new_avatar(aci, name, about, emoji, bytes, &mut rand::rng())
                    .await?;
            }
            None => {
                account_manager
                    .upload_versioned_profile_without_avatar::<_, String>(aci, name, about, emoji, false, &mut rand::rng())
                    .await?;
            }
        }
        let profile = account_manager.retrieve_profile(aci).await?;
        let _ = self.store.save_profile(aci.into(), self.state.data.profile_key, profile).await;
        Ok(())
    }

    pub async fn retrieve_group_avatar(
        &mut self,
        context: GroupContextV2,
    ) -> Result<Option<AvatarBytes>, Error<S::Error>> {
        let master_key_bytes = context
            .master_key()
            .try_into()
            .expect("Master key bytes to be of size 32.");

        // Check if group avatar is cached.
        // TODO: Is there some way to know if this is outdated?
        if let Some(avatar) = self
            .store
            .group_avatar(master_key_bytes)
            .await
            .ok()
            .flatten()
        {
            return Ok(Some(avatar));
        }

        let mut gm = Box::pin(self.groups_manager()).await?;
        let Some(group) = upsert_group(
            &self.store,
            &mut gm,
            context.master_key(),
            &context.revision(),
        )
        .await?
        else {
            return Ok(None);
        };

        // Empty path means no avatar was set.
        if group.avatar.is_empty() {
            return Ok(None);
        }

        let avatar = gm
            .retrieve_avatar(
                &group.avatar,
                GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key_bytes)),
            )
            .await?;
        if let Some(avatar) = &avatar {
            let _ = self.store.save_group_avatar(master_key_bytes, avatar).await;
        }
        Ok(avatar)
    }

    /// moho: a group's picture by the CDN key the group names it by, decrypted - without `retrieve_group_avatar`'s copy
    /// kept per group, which outlives the picture being changed. The caller keeps it by key.
    pub async fn group_avatar_at(
        &mut self,
        master_key: [u8; 32],
        cdn_key: &str,
    ) -> Result<Option<Vec<u8>>, Error<S::Error>> {
        if cdn_key.is_empty() {
            return Ok(None);
        }
        let mut gm = Box::pin(self.groups_manager()).await?;
        Ok(gm
            .retrieve_avatar(cdn_key, GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key)))
            .await?)
    }

    pub async fn retrieve_profile_avatar_by_uuid(
        &mut self,
        uuid: Uuid,
        profile_key: ProfileKey,
    ) -> Result<Option<AvatarBytes>, Error<S::Error>> {
        // Check if profile avatar is cached.
        // TODO: Is there some way to know if this is outdated?
        if let Some(avatar) = self
            .store
            .profile_avatar(uuid, profile_key)
            .await
            .ok()
            .flatten()
        {
            return Ok(Some(avatar));
        }

        let profile =
            if let Some(profile) = self.store.profile(uuid, profile_key).await.ok().flatten() {
                profile
            } else {
                self.retrieve_profile_by_uuid(uuid, profile_key).await?
            };

        let Some(avatar) = profile.avatar.as_ref() else {
            return Ok(None);
        };

        let mut websocket = self.unidentified_websocket().await?;

        let mut avatar_stream = websocket.retrieve_profile_avatar(avatar).await?;
        // 10MB is what Signal Android allocates
        let mut contents = Vec::with_capacity(10 * 1024 * 1024);
        let len = avatar_stream.read_to_end(&mut contents).await?;
        contents.truncate(len);

        let cipher = ProfileCipher::new(profile_key);

        let avatar = cipher.decrypt_avatar(&contents)?;
        let _ = self
            .store
            .save_profile_avatar(uuid, profile_key, &avatar)
            .await;
        Ok(Some(avatar))
    }

    async fn groups_manager(
        &self,
    ) -> Result<GroupsManager<InMemoryCredentialsCache>, Error<S::Error>> {
        let service_configuration = self.state.service_configuration();
        let server_public_params = service_configuration.zkgroup_server_public_params;

        let groups_credentials_cache = InMemoryCredentialsCache::default();
        let groups_manager = GroupsManager::new(
            self.state.data.service_ids.clone(),
            self.identified_push_service(),
            self.unidentified_websocket().await?,
            groups_credentials_cache,
            server_public_params,
        );

        Ok(groups_manager)
    }

    /// See [`sync_groups_from_storage_service`].
    pub(super) async fn sync_groups_from_storage_service(&self) -> Result<(), Error<S::Error>> {
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        sync_groups_from_storage_service(
            &self.store,
            self.identified_push_service(),
            &mut groups_manager,
        )
        .await
    }

    /// moho: the account's storage service, signed in, for reading what the phone keeps there (contacts, groups,
    /// the account's settings). Upstream reads it only for groups.
    pub async fn storage_service(&self) -> Result<StorageService, Error<S::Error>> {
        let master_key = self
            .store
            .fetch_master_key()
            .await?
            .ok_or(Error::MissingKeyError("master_key".into()))?;
        let storage_key = StorageServiceKey::from_master_key(&master_key);
        Ok(StorageService::new(self.identified_push_service(), storage_key).await?)
    }

    /// moho: changes a group. `build` makes the change's actions from the group as it is now and the group's
    /// operations (which encrypt what has to be encrypted); the revision is filled in here (the group's id is the
    /// server's). The change goes to the group server, the group's new state is saved, and every member - and anybody the
    /// change took out - is sent it, so their clients apply it. Answers the new state, or `None` when the change took the
    /// account itself out (leaving): the group is then marked left; and the change as the server signed it, which the
    /// caller can say in its own conversation (nothing comes back to say it).
    pub async fn change_group(
        &mut self,
        master_key: [u8; 32],
        build: impl FnOnce(
            &libsignal_service::groups_v2::GroupOperations,
            &crate::model::groups::Group,
        ) -> Result<libsignal_service::proto::group_change::Actions, String>,
        timestamp: u64,
    ) -> Result<(Option<crate::model::groups::Group>, libsignal_service::proto::GroupChange), Error<S::Error>> {
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        // The group as the server has it now: a change is made to one revision, and is refused when that is not the
        // newest (somebody else's change that has not reached this device yet).
        let before = upsert_group(&self.store, &mut groups_manager, &master_key, &u32::MAX)
            .await?
            .ok_or(Error::UnknownGroup)?;
        let secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
        let operations = libsignal_service::groups_v2::GroupOperations::new(secret_params);
        let mut actions = build(&operations, &before).map_err(Error::GroupChange)?;
        actions.version = before.revision + 1;
        // The group id is the server's to fill in: a change that sets it is refused (HTTP 400, "requested actions must not
        // set group id", seen on the first real account).
        let authorization = groups_manager
            .get_authorization_for_today(&mut rng(), secret_params)
            .await?;
        let signed = self
            .identified_push_service()
            .patch_group(authorization, actions, None)
            .await?;
        let after = self
            .after_group_change(&mut groups_manager, master_key, Some(&before), signed.clone(), timestamp)
            .await?;
        Ok((after, signed))
    }

    /// moho: accepts an invitation to a group: the account, listed as invited (by its ACI, or by its number's PNI when
    /// `by_pni`), becomes a member by presenting its profile key credential, as Signal-Android's
    /// `GroupsV2Operations.createAcceptInviteChange` and `createAcceptPniInviteChange` build it.
    pub async fn accept_group_invitation(
        &mut self,
        master_key: [u8; 32],
        by_pni: bool,
        timestamp: u64,
    ) -> Result<(Option<crate::model::groups::Group>, libsignal_service::proto::GroupChange), Error<S::Error>> {
        use libsignal_service::proto::group_change::{actions, Actions};
        let own = self.state.data.service_ids.aci();
        let credential = self
            .profile_key_credential(own)
            .await?
            .ok_or(Error::GroupChange("this account's own profile key is not known".into()))?;
        let params = self.state.service_configuration().zkgroup_server_public_params;
        self.change_group(
            master_key,
            |operations, _| {
                let presentation = operations.create_member_presentation(&params, &credential);
                let mut change = Actions::default();
                if by_pni {
                    change.promote_members_pending_pni_aci_profile_key.push(
                        actions::PromoteMemberPendingPniAciProfileKeyAction { presentation, ..Default::default() },
                    );
                } else {
                    change.promote_members_pending_profile_key.push(
                        actions::PromoteMemberPendingProfileKeyAction { presentation, ..Default::default() },
                    );
                }
                Ok(change)
            },
            timestamp,
        )
        .await
    }

    /// moho: puts a picture up as a group's avatar (encrypted with the group's key, uploaded to the CDN), and answers the
    /// key a change names it by (`ModifyAvatarAction`). The change itself is made with `change_group`.
    pub async fn upload_group_avatar(
        &mut self,
        master_key: [u8; 32],
        picture: &[u8],
    ) -> Result<String, Error<S::Error>> {
        let secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
        let operations = libsignal_service::groups_v2::GroupOperations::new(secret_params);
        let encrypted = operations.encrypt_avatar(picture, &mut rng());
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        let authorization = groups_manager
            .get_authorization_for_today(&mut rng(), secret_params)
            .await?;
        Ok(self
            .identified_push_service()
            .upload_group_avatar(authorization, encrypted)
            .await?)
    }

    /// moho: waits (up to `timeout_secs`) for the phone to say where the message history it transfers is.
    pub async fn transfer_archive(
        &mut self,
        timeout_secs: u32,
    ) -> Result<Option<libsignal_service::websocket::linking::TransferArchive>, Error<S::Error>> {
        Ok(self.identified_websocket(false).await?.transfer_archive(timeout_secs).await?)
    }

    /// moho: downloads the transferred history (still encrypted) from its CDN.
    pub async fn download_transfer_archive(&self, cdn: u32, key: &str) -> Result<Vec<u8>, Error<S::Error>> {
        Ok(self.identified_push_service().download_cdn_file(cdn, key).await?)
    }

    /// moho: a group call's membership proof: the group server's token for this account in this group, as UTF-8 bytes
    /// (as Signal's apps hand it to RingRTC).
    pub async fn group_call_proof(&mut self, master_key: [u8; 32]) -> Result<Vec<u8>, Error<S::Error>> {
        let secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        let authorization = groups_manager
            .get_authorization_for_today(&mut rng(), secret_params)
            .await?;
        Ok(self
            .identified_push_service()
            .group_external_credential(authorization)
            .await?
            .into_bytes())
    }

    /// moho: the call link auth credentials the chat server gives for these days (serialized
    /// `CallLinkAuthCredentialResponse`s, by redemption time in seconds).
    pub async fn call_link_auth_credentials(&mut self, start: u64, end: u64) -> Result<Vec<(u64, Vec<u8>)>, Error<S::Error>> {
        Ok(self.identified_websocket(false).await?.call_link_auth_credentials(start, end).await?)
    }

    /// moho: the credential to make a call link's room, for a serialized `CreateCallLinkCredentialRequest`.
    pub async fn create_call_link_credential(&mut self, request: &[u8]) -> Result<Vec<u8>, Error<S::Error>> {
        Ok(self.identified_websocket(false).await?.create_call_link_credential(request).await?)
    }

    /// moho: saves a group's state after a change and tells everybody concerned.
    async fn after_group_change(
        &mut self,
        groups_manager: &mut GroupsManager<InMemoryCredentialsCache>,
        master_key: [u8; 32],
        before: Option<&crate::model::groups::Group>,
        signed: libsignal_service::proto::GroupChange,
        timestamp: u64,
    ) -> Result<Option<crate::model::groups::Group>, Error<S::Error>> {
        use libsignal_service::prelude::ProtobufMessage;
        let own = self.state.data.service_ids.aci();
        let message = |revision: u32| DataMessage {
            group_v2: Some(libsignal_service::proto::GroupContextV2 {
                master_key: Some(master_key.to_vec()),
                revision: Some(revision),
                group_change: Some(signed.encode_to_vec()),
            }),
            timestamp: Some(timestamp),
            ..Default::default()
        };
        let encrypted = match groups_manager.fetch_encrypted_group(&mut rng(), &master_key).await {
            Ok(encrypted) => encrypted,
            // Out of the group: the server no longer shows it. Those who were in it are told one by one.
            Err(libsignal_service::prelude::ServiceError::Unauthorized) => {
                self.store.mark_group_left(master_key).await?;
                if let Some(before) = before {
                    let told = message(before.revision + 1);
                    for member in before.members.iter().filter(|m| m.aci != own) {
                        if let Err(error) = self.send_message(member.aci, told.clone(), timestamp).await {
                            warn!(%error, "a member of a group left was not told");
                        }
                    }
                }
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        self.store.save_group(master_key, decrypt_group(&master_key, encrypted)?).await?;
        let after = self.store.group(master_key).await?.ok_or(Error::UnknownGroup)?;
        let told = message(after.revision);
        // The members as they are now, then whoever the change took out: they learn of it too.
        self.send_message_to_group(&master_key, told.clone(), timestamp).await?;
        if let Some(before) = before {
            for gone in before.members.iter().filter(|m| m.aci != own && !after.is_member(&m.aci)) {
                if let Err(error) = self.send_message(gone.aci, told.clone(), timestamp).await {
                    warn!(%error, "a member taken out of a group was not told");
                }
            }
        }
        Ok(Some(after))
    }

    /// moho: a person's expiring profile key credential, for adding them to a group directly. `None` when their
    /// profile key is not known (they can then only be invited).
    pub async fn profile_key_credential(
        &self,
        aci: Aci,
    ) -> Result<Option<libsignal_service::zkgroup::profiles::ExpiringProfileKeyCredential>, Error<S::Error>> {
        let profile_key = if aci == self.state.data.service_ids.aci() {
            Some(self.state.data.profile_key())
        } else {
            self.store.profile_key(&aci.into()).await?
        };
        let Some(profile_key) = profile_key else { return Ok(None) };
        let params = self.state.service_configuration().zkgroup_server_public_params;
        let mut ws = self.identified_websocket(false).await?;
        Ok(Some(ws.retrieve_profile_key_credential(aci, profile_key, &params).await?))
    }

    /// moho: the action that adds a person to a group directly, when their credential can be had (`None`: they can
    /// only be invited).
    pub async fn add_member_action(
        &self,
        aci: Aci,
        operations: &libsignal_service::groups_v2::GroupOperations,
    ) -> Result<Option<libsignal_service::proto::group_change::actions::AddMemberAction>, Error<S::Error>> {
        let Some(credential) = self.profile_key_credential(aci).await? else { return Ok(None) };
        let params = self.state.service_configuration().zkgroup_server_public_params;
        Ok(Some(operations.build_add_member_action_with_credential(
            &credential,
            libsignal_service::groups_v2::Role::Default,
            &params,
        )))
    }

    /// moho: makes a group with the account as its only admin and `members` in it (each added directly when their
    /// credential can be had, invited otherwise), saves it and tells the members. Answers its master key.
    pub async fn create_group(
        &mut self,
        title: &str,
        members: &[Aci],
        timer_seconds: u32,
        timestamp: u64,
    ) -> Result<[u8; 32], Error<S::Error>> {
        use libsignal_service::groups_v2::{GroupMemberCandidate, Timer};
        let own = self.state.data.service_ids.aci();
        let own_credential = self
            .profile_key_credential(own)
            .await?
            .ok_or(Error::GroupChange("this account's own profile key is not known".into()))?;
        let mut candidates = Vec::new();
        for aci in members.iter().filter(|a| **a != own) {
            let credential = match self.profile_key_credential(*aci).await {
                Ok(found) => found,
                Err(error) => {
                    warn!(%error, "no credential for a new group's member; inviting instead");
                    None
                }
            };
            candidates.push(GroupMemberCandidate { service_id: (*aci).into(), credential });
        }
        let master_key: [u8; 32] = rand::random();
        let secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
        let operations = libsignal_service::groups_v2::GroupOperations::new(secret_params);
        let params = self.state.service_configuration().zkgroup_server_public_params;
        let timer = (timer_seconds > 0).then_some(Timer { duration: timer_seconds });
        // moho: the server refuses a new group whose access rules are unset (HTTP 400, seen on the first real account).
        // These are what Signal's own clients make a group with: members edit it and add people, no joining by link.
        let access = libsignal_service::groups_v2::AccessControl {
            attributes: libsignal_service::groups_v2::AccessRequired::Member,
            members: libsignal_service::groups_v2::AccessRequired::Member,
            add_from_invite_link: libsignal_service::groups_v2::AccessRequired::Unsatisfiable,
            member_label: libsignal_service::groups_v2::AccessRequired::Member,
        };
        let group = operations
            .encrypt_group_with_credentials(title, None, timer.as_ref(), Some(&access), &own_credential, &candidates, &params, String::new(), &mut rng())
            .map_err(|e| Error::GroupChange(format!("the group could not be made: {e:?}")))?;
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        let authorization = groups_manager
            .get_authorization_for_today(&mut rng(), secret_params)
            .await?;
        self.identified_push_service()
            .create_group(authorization, group)
            .await?;
        let encrypted = groups_manager
            .fetch_encrypted_group(&mut rng(), &master_key)
            .await?;
        let made = decrypt_group(&master_key, encrypted)?;
        let revision = made.version;
        self.store.save_group(master_key, made).await?;
        let message = DataMessage {
            group_v2: Some(libsignal_service::proto::GroupContextV2 {
                master_key: Some(master_key.to_vec()),
                revision: Some(revision),
                group_change: None,
            }),
            timestamp: Some(timestamp),
            ..Default::default()
        };
        self.send_message_to_group(&master_key, message, timestamp).await?;
        Ok(master_key)
    }

    /// moho: what a group link shows: the group's title, how many members, whether an admin approves who joins, and
    /// the revision. Read with the link's own key and password; joining is `join_group_by_link`.
    pub async fn group_link_info(
        &mut self,
        master_key: [u8; 32],
        password: &[u8],
    ) -> Result<(String, u32, bool, u32), Error<S::Error>> {
        let secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        let authorization = groups_manager
            .get_authorization_for_today(&mut rng(), secret_params)
            .await?;
        let info = self
            .identified_push_service()
            .group_join_info(authorization, password)
            .await?;
        let operations = libsignal_service::groups_v2::GroupOperations::new(secret_params);
        let title = operations.decrypt_title(&info.title);
        let needs_approval = info.add_from_invite_link()
            == libsignal_service::proto::access_control::AccessRequired::Administrator;
        Ok((title, info.member_count, needs_approval, info.version))
    }

    /// moho: joins a group through its link: straight in when anybody with the link may join, as a request for an
    /// admin to approve otherwise. Answers whether the account is in now (false: waiting for approval).
    pub async fn join_group_by_link(
        &mut self,
        master_key: [u8; 32],
        password: &[u8],
        timestamp: u64,
    ) -> Result<bool, Error<S::Error>> {
        use libsignal_service::proto::{access_control::AccessRequired, group_change::actions};
        let secret_params = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
        let operations = libsignal_service::groups_v2::GroupOperations::new(secret_params);
        let params = self.state.service_configuration().zkgroup_server_public_params;
        let own = self.state.data.service_ids.aci();
        let own_credential = self
            .profile_key_credential(own)
            .await?
            .ok_or(Error::GroupChange("this account's own profile key is not known".into()))?;
        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        let authorization = groups_manager
            .get_authorization_for_today(&mut rng(), secret_params)
            .await?;
        let info = self
            .identified_push_service()
            .group_join_info(authorization.clone(), password)
            .await?;
        let presentation = operations.create_member_presentation(&params, &own_credential);
        let member = libsignal_service::proto::Member {
            presentation,
            role: libsignal_service::proto::member::Role::Default as i32,
            ..Default::default()
        };
        let direct = info.add_from_invite_link() == AccessRequired::Any;
        let mut change = libsignal_service::proto::group_change::Actions {
            version: info.version + 1,
            // Not group_id: the server fills it in, and refuses a change that sets it.
            ..Default::default()
        };
        if direct {
            change.add_members.push(actions::AddMemberAction { added: Some(member), join_from_invite_link: true });
        } else {
            change.add_members_pending_admin_approval.push(actions::AddMemberPendingAdminApprovalAction {
                added: Some(libsignal_service::proto::MemberPendingAdminApproval { presentation: member.presentation, ..Default::default() }),
            });
        }
        let signed = self
            .identified_push_service()
            .patch_group(authorization, change, Some(password))
            .await?;
        if direct {
            self.after_group_change(&mut groups_manager, master_key, None, signed, timestamp).await?;
        }
        Ok(direct)
    }

    /// Starts receiving and storing messages.
    ///
    /// As a client, it is heavily recommended to process incoming messages and wait for the `Received::QueueEmpty` messages
    /// until giving the ability for users to send messages. That way, all possible updates (sessions, profile keys, sender keys)
    /// are processed _before_ trying to encrypt and send messages, which might get rejected by recipients otherwise.
    ///
    /// Returns a [futures::Stream] of messages to consume. Messages will also be stored by the implementation of the [Store].
    pub async fn receive_messages(
        &mut self,
    ) -> Result<impl Stream<Item = Received>, Error<S::Error>> {
        struct StreamState<Receiver, Store, AciStore, PniStore> {
            store: Store,
            identified_websocket: SignalWebSocket<websocket::Identified>,
            unidentified_websocket: SignalWebSocket<websocket::Unidentified>,
            encrypted_messages: Receiver,
            message_receiver: MessageReceiver,
            service_cipher_aci: ServiceCipher<AciStore>,
            service_cipher_pni: ServiceCipher<PniStore>,
            groups_manager: GroupsManager<InMemoryCredentialsCache>,
            identified_push_service: PushService,
            service_ids: ServiceIds,
            message_sender: MessageSender<AciStore>,
            account_entropy_pool: Option<AccountEntropyPool>,
            registration_type: RegistrationType,
            /// moho: the envelope handled last, acknowledged when the next one is asked for: by then it has been decrypted,
            /// saved, and dealt with by whoever reads this stream.
            unacknowledged: Option<Acknowledgement>,
        }

        let identified_push_service = self.identified_push_service();
        // NB: here, we initialise a *fresh* Signal websocket, which means any other use of the previous one will go into nirvana
        let identified_websocket = self.identified_websocket(true).await?;

        let mut account_manager = AccountManager::new(
            identified_push_service.clone(),
            identified_websocket.clone(),
            None,
        );

        let store_inner = self.store.clone();
        let registration_data_inner = self.registration_data().clone();

        // We make a task to update the account attributes and refresh pre keys as needed that will
        // only yield a value if one of the two operations fail (stop signal).
        //
        // This is necessary because in this context, we can't do the classic tokio::spawn with a
        // oneshot::channel() or CancellationToken because of !Send constraints in the Store.
        let refresh_registration_task = async move {
            if let Err(error) =
                set_account_attributes(&mut account_manager, &store_inner, &registration_data_inner)
                    .await
            {
                error!(%error, "failed to set account attributes, this is problematic and should never happen!");
            }

            if let Err(error) = register_pre_keys(&store_inner, &mut account_manager).await {
                error!(%error, "failed to register pre-keys, this is problematic and should never happen!");
            }

            // Never return, which keeps the messages stream alive.
            future::pending::<()>().await
        };

        let encrypted_messages = MessagePipe::from_socket(identified_websocket.clone());

        let init = StreamState {
            store: self.store.clone(),
            identified_websocket,
            unidentified_websocket: self.unidentified_websocket().await?,
            encrypted_messages: Box::pin(encrypted_messages.stream()),
            message_receiver: MessageReceiver::new(identified_push_service.clone()),
            service_cipher_aci: self.new_service_cipher_aci(),
            service_cipher_pni: self.new_service_cipher_pni(),
            groups_manager: Box::pin(self.groups_manager()).await?,
            identified_push_service,
            service_ids: self.state.data.service_ids.clone(),
            message_sender: self.new_message_sender().await?,
            account_entropy_pool: self.account_entropy_pool().await?,
            registration_type: self.registration_type(),
            unacknowledged: None,
        };

        debug!("starting to consume incoming message stream");

        let incoming_messages_stream = futures::stream::unfold(init, |mut state| {
            async move {
                loop {
                    if let Some(handled) = state.unacknowledged.take() {
                        handled.acknowledge();
                    }
                    match state.encrypted_messages.next().await {
                        Some(Ok(Incoming::Envelope(envelope, acknowledgement))) => {
                            state.unacknowledged = Some(acknowledgement);
                            let envelope = {
                                // the permit is released at the end of the block (impl Drop)
                                match envelope.parse_destination_service_id() {
                                    None => {
                                        warn!("Message has no destination service ID, dropping.");
                                        continue;
                                    }
                                    Some(ServiceId::Aci(_)) => {
                                        state
                                            .service_cipher_aci
                                            .open_envelope(envelope, &mut rand::rng())
                                            .await
                                    }
                                    Some(ServiceId::Pni(pni)) => {
                                        if pni == state.service_ids.pni()
                                            && envelope.parse_source_service_id().is_none()
                                        {
                                            warn!("Got a sealed sender message to our PNI? Invalid message, ignoring.");
                                            continue;
                                        }
                                        state
                                            .service_cipher_pni
                                            .open_envelope(envelope, &mut rng())
                                            .await
                                    }
                                }
                            };
                            match envelope {
                                Ok(Some(content)) => {
                                    if let ContentBody::DecryptionErrorMessage(e) = &content.body {
                                        error!(
                                            error = ?e,
                                            "got error decrypting a message"
                                        );
                                        return Some((
                                            Received::DecryptionError(content.metadata.sender),
                                            state,
                                        ));
                                    }

                                    if let ContentBody::SynchronizeMessage(SyncMessage {
                                        content: Some(SyncContent::Request(request)),
                                        ..
                                    }) = &content.body
                                    {
                                        use libsignal_service::content::sync_message::request::Type as RequestType;

                                        match request.r#type() {
                                            RequestType::Contacts => {
                                                let contacts = state
                                                    .store
                                                    .contacts()
                                                    .await
                                                    .map(|i| {
                                                        i.collect::<Result<Vec<_>, _>>()
                                                            .unwrap_or_default()
                                                    })
                                                    .unwrap_or_default();

                                                let mut message_sender =
                                                    state.message_sender.clone();
                                                let aci = state.service_ids.aci();
                                                tokio::task::spawn_local(async move {
                                                    let result = message_sender
                                                    .send_contact_details(
                                                        &ServiceId::Aci(aci),
                                                        None,
                                                        contacts.into_iter().map(|c| libsignal_service::sender::ContactDetails {
                                                            number: c.phone_number.map(|p| p.to_string()),
                                                            aci: Some(c.uuid.to_string()),
                                                            aci_binary: Some(c.uuid.into_bytes().into()),
                                                            name: Some(c.name),
                                                            avatar: c.avatar.map(|a| libsignal_service::proto::contact_details::Avatar {
                                                                content_type: Some(a.content_type),
                                                                length: a.reader.len().try_into().ok(),
                                                            }),
                                                            expire_timer: Some(c.expire_timer),
                                                            expire_timer_version: Some(c.expire_timer_version),
                                                            inbox_position: None,
                                                        }),
                                                        false,
                                                        true,
                                                    )
                                                    .await;

                                                    if let Err(error) = result {
                                                        warn!(%error, "Error sending contact details to other devices");
                                                    }
                                                });
                                            }
                                            RequestType::Keys => {
                                                let mut message_sender =
                                                    state.message_sender.clone();
                                                let account_entropy_pool = state
                                                    .account_entropy_pool
                                                    .as_ref()
                                                    .map(|aep| aep.to_string());
                                                tokio::task::spawn_local(async move {
                                                    let result = message_sender.send_sync_message(SyncMessage {
                                                        content: Some(SyncContent::Keys(libsignal_service::content::sync_message::Keys {
                                                            account_entropy_pool,
                                                            media_root_backup_key: None,
                                                        })),
                                                        ..SyncMessage::with_padding(&mut rand::rng())
                                                    }).await;

                                                    if let Err(error) = result {
                                                        warn!(%error, "Error sending keys to other devices");
                                                    }
                                                });
                                            }
                                            RequestType::Blocked => {
                                                warn!("storing blocked user is not implemented yet! we will not report blocked users to the device requesting the sync.");
                                                let mut message_sender =
                                                    state.message_sender.clone();
                                                tokio::task::spawn_local(async move {
                                                    let result = message_sender.send_sync_message(SyncMessage {
                                                    content: Some(SyncContent::Blocked(libsignal_service::content::sync_message::Blocked {
                                                        numbers: vec![],
                                                        acis: vec![],
                                                        acis_binary: vec![],
                                                        group_ids: vec![],
                                                    })),
                                                    ..SyncMessage::with_padding(&mut rand::rng())
                                                }).await;

                                                    if let Err(error) = result {
                                                        warn!(%error, "Error sending blocked contacts to other devices");
                                                    }
                                                });
                                            }
                                            t => {
                                                info!(type = ?t, "Got sync request of currently unhandled type")
                                            }
                                        }
                                    }

                                    // contacts synchronization sent from the primary device (happens after linking, or on demand)
                                    if let ContentBody::SynchronizeMessage(SyncMessage {
                                        content: Some(SyncContent::Contacts(contacts)),
                                        ..
                                    }) = &content.body
                                    {
                                        match state
                                            .message_receiver
                                            .retrieve_contacts(contacts)
                                            .await
                                        {
                                            Ok(contacts) => {
                                                info!("saving contacts");
                                                for contact in contacts.filter_map(Result::ok) {
                                                    if let Err(error) = state
                                                        .store
                                                        .save_contact(&contact.into())
                                                        .await
                                                    {
                                                        warn!(%error, "failed to save contacts");
                                                        break;
                                                    }
                                                }
                                            }
                                            Err(error) => {
                                                warn!(%error, "failed to retrieve contacts");
                                            }
                                        }

                                        return Some((Received::Contacts, state));
                                    }

                                    // sticker pack operations
                                    if let ContentBody::SynchronizeMessage(SyncMessage {
                                        sticker_pack_operation,
                                        ..
                                    }) = &content.body
                                    {
                                        for operation in sticker_pack_operation {
                                            match operation.r#type() {
                                                sticker_pack_operation::Type::Install => {
                                                    let store = state.store.clone();
                                                    let unidentified_websocket =
                                                        state.unidentified_websocket.clone();
                                                    let operation = operation.clone();

                                                    // download stickers in the background
                                                    tokio::spawn(async move {
                                                        match download_sticker_pack(
                                                            store,
                                                            unidentified_websocket,
                                                            &operation,
                                                        )
                                                        .await
                                                        {
                                                            Ok(sticker_pack) => {
                                                                debug!(
                                                                "downloaded sticker pack: {} made by {}",
                                                                sticker_pack.manifest.title,
                                                                sticker_pack.manifest.author
                                                            );
                                                            }
                                                            Err(error) => error!(
                                                                %error,
                                                                "failed to download sticker pack"
                                                            ),
                                                        }
                                                    });
                                                }
                                                sticker_pack_operation::Type::Remove => match state
                                                    .store
                                                    .remove_sticker_pack(operation.pack_id())
                                                    .await
                                                {
                                                    Ok(was_present) => {
                                                        debug!(was_present, "removed stick pack")
                                                    }
                                                    Err(error) => {
                                                        error!(
                                                            %error,
                                                            "failed to remove sticker pack"
                                                        )
                                                    }
                                                },
                                            }
                                        }
                                    }

                                    // key synchronization sent from the primary device
                                    if let ContentBody::SynchronizeMessage(SyncMessage {
                                        content: Some(SyncContent::Keys(keys)),
                                        ..
                                    }) = &content.body
                                    {
                                        debug!("received key sync message");
                                        if state.registration_type == RegistrationType::Primary {
                                            warn!("received a key sync message as a primary device; ignoring")
                                        } else {
                                            match keys
                                                .account_entropy_pool
                                                .as_ref()
                                                .map(|s| AccountEntropyPool::from_str(s))
                                            {
                                                Some(Ok(aep)) => {
                                                    if let Err(error) = state
                                                        .store
                                                        .store_account_entropy_pool(Some(&aep))
                                                        .await
                                                    {
                                                        error!(%error, "failed to store account entropy pool");
                                                    }
                                                    state.account_entropy_pool = Some(aep);
                                                }
                                                Some(Err(error)) => {
                                                    warn!(%error, "cannot convert account entropy pool from string")
                                                }
                                                None => {}
                                            }
                                        }
                                    }

                                    // The primary device told us to fetch stuff again from the storage service.
                                    if let ContentBody::SynchronizeMessage(SyncMessage {
                                        content: Some(SyncContent::FetchLatest(fetch_latest)),
                                        ..
                                    }) = &content.body
                                    {
                                        if fetch_latest.r#type()
                                            == sync_message::fetch_latest::Type::StorageManifest
                                        {
                                            if let Err(error) = sync_groups_from_storage_service(
                                                &state.store,
                                                state.identified_push_service.clone(),
                                                &mut state.groups_manager,
                                            )
                                            .await
                                            {
                                                warn!(%error, "failed to sync groups from the storage service");
                                            }
                                        }
                                    }

                                    // group update
                                    if let ContentBody::DataMessage(DataMessage {
                                        group_v2:
                                            Some(GroupContextV2 {
                                                master_key: Some(master_key_bytes),
                                                revision: Some(revision),
                                                ..
                                            }),
                                        ..
                                    })
                                    | ContentBody::SynchronizeMessage(SyncMessage {
                                        content:
                                            Some(SyncContent::Sent(sync_message::Sent {
                                                message:
                                                    Some(DataMessage {
                                                        group_v2:
                                                            Some(GroupContextV2 {
                                                                master_key: Some(master_key_bytes),
                                                                revision: Some(revision),
                                                                ..
                                                            }),
                                                        ..
                                                    }),
                                                ..
                                            })),
                                        ..
                                    }) = &content.body
                                    {
                                        // there's two things to implement: the group metadata (fetched from HTTP API)
                                        // and the group changes, which are part of the protobuf messages
                                        // this means we kinda need our own internal representation of groups inside of presage?
                                        if let Ok(Some(_)) = upsert_group(
                                            &state.store,
                                            &mut state.groups_manager,
                                            master_key_bytes,
                                            revision,
                                        )
                                        .await
                                        {
                                            trace!("upserted group");
                                        }
                                    }

                                    if let Err(error) = save_message(
                                        &mut state.store,
                                        &mut state.identified_websocket,
                                        content.clone(),
                                        None,
                                    )
                                    .await
                                    {
                                        error!(%error, "error saving message to store");
                                    }

                                    return Some((Received::Content(Box::new(content)), state));
                                }
                                Ok(None) => {
                                    debug!("empty envelope, message will be skipped!")
                                }
                                Err(error) => {
                                    error!(%error, "error opening envelope, message will be skipped!");
                                    if let libsignal_service::prelude::ServiceError::SealedSenderDecryptionError(libsignal_service::cipher::SealedSenderDecryptionError { sender: Some(sender), .. }) = &error {
                                        if let Some(sender) = ServiceId::parse_from_service_id_string(sender.name()) {
                                            return Some((Received::DecryptionError(sender), state));
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Incoming::QueueEmpty)) => {
                            debug!("got empty queue");
                            if state.account_entropy_pool.is_none() {
                                debug!("device does not have the needed keys; requesting from primary device");

                                let mut message_sender = state.message_sender.clone();
                                tokio::task::spawn_local(async move {
                                    let result = message_sender
                                        .send_sync_message(SyncMessage {
                                            content: Some(SyncContent::Request(
                                                sync_message::Request {
                                                    r#type: Some(
                                                        sync_message::request::Type::Keys.into(),
                                                    ),
                                                },
                                            )),
                                            ..SyncMessage::with_padding(&mut rand::rng())
                                        })
                                        .await;

                                    if let Err(error) = result {
                                        warn!(%error, "Error sending blocked contacts to other devices");
                                    }
                                });
                            }
                            return Some((Received::QueueEmpty, state));
                        }
                        Some(Err(error)) => {
                            error!(%error, "unexpected error in message receiving loop")
                        }
                        None => return None,
                    }
                }
            }
        });

        Ok(Box::pin(
            // We use the returning of the async closure in take_until as a stop signal
            // if the future resolves *anything* the stream will end.
            incoming_messages_stream.take_until(refresh_registration_task),
        ))
    }

    /// Uses Signal's SGX contact discovery service to resolve a phone number to its matching account identity
    #[cfg(feature = "cdsi")]
    pub async fn discover_contacts_by_phone_number<P: TryIntoE164>(
        &mut self,
        phone_numbers: impl IntoIterator<Item = P>,
    ) -> Result<Vec<(PhoneNumber, Option<ServiceId>)>, Error<S::Error>> {
        use libsignal_service::websocket::directory::LookupRequest;

        let mut ws = self.identified_websocket(false).await?;

        let lookup_request = LookupRequest {
            new_e164s: phone_numbers
                .into_iter()
                .filter_map(|p| p.try_into_e164().ok())
                .collect(),
            ..Default::default()
        };

        Ok(ws
            .discover_contacts(lookup_request)
            .await?
            .into_iter()
            .map(|(e164, service_id)| {
                use libsignal_service::utils::phonenumber_from_signal;
                (phonenumber_from_signal(&e164), service_id)
            })
            .collect())
    }

    /// moho: makes `nickname` (with `discriminator`, or a number of the server's choosing from Signal's candidates) the
    /// account's username, with a fresh link. Answers the username, the link's entropy and its handle.
    pub async fn set_username(
        &mut self,
        nickname: &str,
        discriminator: Option<&str>,
    ) -> Result<(String, [u8; 32], Uuid), Error<S::Error>> {
        use libsignal_service::usernames::{NicknameLimits, Username};
        let candidates: Vec<String> = match discriminator {
            Some(d) => vec![format!("{nickname}.{d}")],
            None => Username::candidates_from(&mut rng(), nickname, NicknameLimits::default())?,
        };
        let parsed: Vec<Username> = candidates.iter().map(|c| Username::new(c)).collect::<Result<_, _>>()?;
        let hashes: Vec<[u8; 32]> = parsed.iter().map(Username::hash).collect();
        let mut ws = self.identified_websocket(false).await?;
        let reserved = ws
            .reserve_username_hash(&hashes)
            .await?
            .ok_or(Error::UsernameTaken)?;
        let username = parsed
            .into_iter()
            .find(|u| u.hash() == reserved)
            .ok_or(Error::UsernameTaken)?;
        let randomness: [u8; 32] = rand::random();
        let proof = username.proof(&randomness)?;
        let (entropy, encrypted) =
            libsignal_service::usernames::create_for_username(&mut rng(), username.to_string(), None)
                .map_err(|_| Error::UsernameTaken)?;
        let handle = ws
            .confirm_username_hash(&reserved, &proof, &encrypted)
            .await?
            .ok_or(Error::UsernameTaken)?;
        Ok((username.to_string(), entropy, handle))
    }

    /// moho: takes the account's username away.
    pub async fn delete_username(&mut self) -> Result<(), Error<S::Error>> {
        Ok(self.identified_websocket(false).await?.delete_username_hash().await?)
    }

    /// moho: a fresh link for the account's username (the old one stops working). Answers its entropy and handle.
    pub async fn reset_username_link(&mut self, username: &str) -> Result<([u8; 32], Uuid), Error<S::Error>> {
        let username = libsignal_service::usernames::Username::new(username)?;
        Ok(self.identified_websocket(false).await?.reset_username_link(&username).await?)
    }

    /// Resolves a username (which has a text part and an additional random number) to its account identity
    /// for sending messages.
    pub async fn lookup_username(
        &mut self,
        username: &str,
    ) -> Result<Option<Aci>, Error<S::Error>> {
        let username = Username::new(username)?;
        let mut ws = self.unidentified_websocket().await?;
        let resolved_username = ws.look_up_username(&username).await?;
        Ok(resolved_username)
    }

    /// Sends a messages to the provided [ServiceId].
    /// The timestamp should be set to now and is used by Signal mobile apps
    /// to order messages later, and apply reactions.
    ///
    /// This method will automatically update the [DataMessage::expire_timer] if it is set to
    /// [None] such that the chat will keep the current expire timer. If the expire timer is set,
    /// it will be used as is, and the expire timer version will be incremented.
    pub async fn send_message(
        &mut self,
        recipient: impl Into<ServiceId>,
        message: impl Into<ContentBody>,
        timestamp: u64,
    ) -> Result<(), Error<S::Error>> {
        let mut sender = self.new_message_sender().await?;
        let recipient = recipient.into();

        let online_only = false;
        // TODO: Populate this flag based on the recipient information
        //
        // Issue <https://github.com/whisperfish/presage/issues/252>
        let include_pni_signature = false;
        let thread = Thread::Contact(recipient);
        let mut content_body: ContentBody = message.into();

        self.restore_thread_timer(&thread, &mut content_body).await;
        self.fetch_link_previews(&mut content_body).await;

        let sender_certificate = self.sender_certificate().await?;
        let unidentified_access = self
            .store
            .profile_key(&recipient)
            .await?
            .map(|profile_key| UnidentifiedAccess {
                key: profile_key.derive_access_key().to_vec(),
                certificate: sender_certificate.clone(),
            });

        // we need to put our profile key in DataMessage
        if let ContentBody::DataMessage(message) = &mut content_body {
            message
                .profile_key
                .get_or_insert(self.state.data.profile_key().get_bytes().to_vec());
            message.required_protocol_version = Some(0);
        }

        ensure_data_message_timestamp(&mut content_body, timestamp);

        sender
            .send_message(
                &recipient,
                unidentified_access.as_ref(),
                content_body.clone(),
                timestamp,
                include_pni_signature,
                online_only,
            )
            .await?;

        // save the message
        let content = Content {
            metadata: Metadata {
                sender: self.state.data.service_ids.aci().into(),
                sender_device: self.state.device_id(),
                destination: recipient,
                server_guid: None,
                client_timestamp: chrono::Utc.timestamp_millis_opt(timestamp as i64).unwrap(),
                // Note: Currently no way to get the timestamp the server received the message; just use our timestamp as a fallback.
                server_timestamp: chrono::Utc.timestamp_millis_opt(timestamp as i64).unwrap(),
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                pni_verified: None,
            },
            body: content_body,
        };

        let mut identified_websocket = self.identified_websocket(false).await?;
        save_message(
            &mut self.store,
            &mut identified_websocket,
            content,
            Some(thread),
        )
        .await?;

        Ok(())
    }

    /// Fetches a preview (title, description, image) for the first link in `body`, and
    /// uploads its image as an attachment, ready to be set as the `preview` of the
    /// `DataMessage` sending `body`.
    ///
    /// Returns `None` if `body` has no link to preview.
    ///
    /// This fetches the linked page, which reveals the user's IP address to its server.
    pub async fn link_preview(
        &self,
        body: &str,
    ) -> Result<Option<libsignal_service::proto::Preview>, Error<S::Error>> {
        let client = match self.state.link_preview_client.get() {
            Some(client) => client,
            None => {
                let client = previews::client_builder()
                    .build()
                    .map_err(previews::Error::from)?;
                self.state.link_preview_client.get_or_init(|| client)
            }
        };
        let Some(content) = previews::generate_preview_from_message(body, client).await? else {
            return Ok(None);
        };

        // the preview is still useful without its image
        let image = match previews::build_preview_image(&content) {
            Some((spec, bytes)) => match self.upload_attachment(spec, bytes).await {
                Ok(Ok(pointer)) => Some(pointer),
                Ok(Err(error)) => {
                    warn!(%error, "failed to upload link preview image");
                    None
                }
                Err(error) => {
                    warn!(%error, "failed to upload link preview image");
                    None
                }
            },
            None => None,
        };

        Ok(Some(libsignal_service::proto::Preview {
            url: content.url,
            title: content.title,
            image,
            description: content.description,
            date: content.date,
        }))
    }

    /// Sets a preview of the first link of a data message that has no preview yet.
    async fn fetch_link_previews(&self, content_body: &mut ContentBody) {
        let ContentBody::DataMessage(message) = content_body else {
            return;
        };
        if !message.preview.is_empty() {
            return;
        }
        // moho: only when the person's setting allows it (the phone's "Generate link previews"), which the
        // application says per thread; see libsignal_service::push_service::network.
        if !libsignal_service::push_service::network::for_this_thread().link_previews {
            return;
        }
        let Some(body) = message.body.as_deref() else {
            return;
        };
        match self.link_preview(body).await {
            Ok(preview) => message.preview.extend(preview),
            Err(error) => warn!(%error, "failed to build link preview, sending without"),
        }
    }

    /// Uploads one attachment prior to linking them in a message.
    pub async fn upload_attachment(
        &self,
        spec: AttachmentSpec,
        contents: Vec<u8>,
    ) -> Result<Result<AttachmentPointer, AttachmentUploadError>, Error<S::Error>> {
        Ok(self
            .new_message_sender()
            .await?
            .upload_attachment(spec, contents, &mut rng())
            .await)
    }

    /// Uploads attachments prior to linking them in a message.
    pub async fn upload_attachments(
        &self,
        attachments: Vec<(AttachmentSpec, Vec<u8>)>,
    ) -> Result<Vec<Result<AttachmentPointer, AttachmentUploadError>>, Error<S::Error>> {
        if attachments.is_empty() {
            return Ok(Vec::new());
        }
        let sender = self.new_message_sender().await?;
        let upload = future::join_all(attachments.into_iter().map(move |(spec, contents)| {
            let mut sender = sender.clone();
            async move { sender.upload_attachment(spec, contents, &mut rng()).await }
        }));
        Ok(upload.await)
    }

    /// Sends one message in a group (v2). The `master_key_bytes` is required to have 32 elements.
    ///
    /// This method will automatically update the [DataMessage::expire_timer] if it is set to
    /// [None] such that the chat will keep the current expire timer.
    pub async fn send_message_to_group(
        &mut self,
        master_key_bytes: &[u8],
        message: impl Into<ContentBody>,
        timestamp: u64,
    ) -> Result<(), Error<S::Error>> {
        let mut content_body = message.into();
        let master_key_bytes = master_key_bytes
            .try_into()
            .expect("Master key bytes to be of size 32.");
        let thread = Thread::Group(master_key_bytes);

        self.restore_thread_timer(&thread, &mut content_body).await;
        self.fetch_link_previews(&mut content_body).await;
        ensure_data_message_timestamp(&mut content_body, timestamp);

        let mut sender = self.new_message_sender().await?;

        let mut groups_manager = Box::pin(self.groups_manager()).await?;
        let Some(group) =
            upsert_group(&self.store, &mut groups_manager, &master_key_bytes, &0).await?
        else {
            return Err(Error::UnknownGroup);
        };

        let sender_certificate = self.sender_certificate().await?;
        let mut recipients = Vec::new();
        for member in group
            .members
            .into_iter()
            .filter(|m| m.aci != self.state.data.service_ids.aci())
        {
            let unidentified_access =
                self.store
                    .profile_key(&member.aci.into())
                    .await?
                    .map(|profile_key| UnidentifiedAccess {
                        key: profile_key.derive_access_key().to_vec(),
                        certificate: sender_certificate.clone(),
                    });
            let include_pni_signature = false;
            recipients.push((
                member.aci.into(),
                unidentified_access,
                include_pni_signature,
            ));
        }

        let online_only = false;
        let recipients_for_errors: Vec<ServiceId> = recipients.iter().map(|(id, _, _)| *id).collect();
        let results = sender
            .send_message_to_group(recipients, content_body.clone(), timestamp, online_only)
            .await;

        // moho: a send that reached nobody fails as before; one that reached some members is saved and the others are
        // answered as `Error::PartialGroupSend`, so a retry does not send it twice to those who have it.
        let recipient_ids: Vec<ServiceId> = recipients_for_errors;
        let mut delivered = 0usize;
        let mut failed = Vec::new();
        for (who, res) in recipient_ids.into_iter().zip(results) {
            match res {
                Ok(_) => delivered += 1,
                // Ignore any NotFound errors, those mean that e.g. some contact in a group deleted his account.
                Err(MessageSenderError::NotFound { service_id }) => {
                    debug!(service_id = %service_id.service_id_string(), "recipient not found, skipping sent message result");
                }
                Err(error) => failed.push((who, error)),
            }
        }
        if delivered == 0 && !failed.is_empty() {
            return Err(failed.remove(0).1.into());
        }

        let content = Content {
            metadata: Metadata {
                sender: self.state.data.service_ids.aci().into(),
                destination: self.state.data.service_ids.aci().into(),
                sender_device: self.state.device_id(),
                server_guid: None,
                client_timestamp: chrono::Utc.timestamp_millis_opt(timestamp as i64).unwrap(),
                // Note: Currently no way to get the timestamp the server received the message; just use our timestamp as a fallback.
                server_timestamp: chrono::Utc.timestamp_millis_opt(timestamp as i64).unwrap(),
                needs_receipt: false, // TODO: this is just wrong
                unidentified_sender: false,
                was_plaintext: false,
                pni_verified: None,
            },
            body: content_body,
        };

        let mut identified_websocket = self.identified_websocket(false).await?;
        save_message(
            &mut self.store,
            &mut identified_websocket,
            content,
            Some(thread),
        )
        .await?;

        if !failed.is_empty() {
            return Err(Error::PartialGroupSend(failed));
        }
        Ok(())
    }

    /// moho: sends a story to these people (My Story or a custom list, named by `story_lists`, the distribution list
    /// ids the account's other devices see it went to). Not saved to any conversation. Answers like a group send: an
    /// error when it reached nobody, `Error::PartialGroupSend` naming who it missed otherwise.
    pub async fn send_story_to(
        &mut self,
        people: &[Aci],
        story: libsignal_service::proto::StoryMessage,
        timestamp: u64,
        story_lists: &[String],
    ) -> Result<(), Error<S::Error>> {
        self.send_to_people(people, ContentBody::StoryMessage(story), timestamp, story_lists)
            .await
    }

    /// moho: sends one content to these people, as a group send does (sealed where their profile key allows), synced to
    /// the account's other devices where it is a kind that is synced, and saved to no conversation. Answers like
    /// `send_message_to_group` (`Error::PartialGroupSend` naming who it missed).
    pub async fn send_to_people(
        &mut self,
        people: &[Aci],
        content: ContentBody,
        timestamp: u64,
        story_lists: &[String],
    ) -> Result<(), Error<S::Error>> {
        let mut sender = self.new_message_sender().await?;
        let sender_certificate = self.sender_certificate().await?;
        let own = self.state.data.service_ids.aci();
        let mut recipients = Vec::new();
        for aci in people.iter().filter(|a| **a != own) {
            let unidentified_access = self.store.profile_key(&(*aci).into()).await?.map(|profile_key| UnidentifiedAccess {
                key: profile_key.derive_access_key().to_vec(),
                certificate: sender_certificate.clone(),
            });
            recipients.push(((*aci).into(), unidentified_access, false));
        }
        let ids: Vec<ServiceId> = recipients.iter().map(|(id, _, _)| *id).collect();
        let results = sender
            .send_message_to_many(recipients, content, timestamp, false, story_lists)
            .await;
        let mut delivered = 0usize;
        let mut failed = Vec::new();
        for (who, res) in ids.into_iter().zip(results) {
            match res {
                Ok(_) => delivered += 1,
                Err(MessageSenderError::NotFound { .. }) => {}
                Err(error) => failed.push((who, error)),
            }
        }
        if delivered == 0 && !failed.is_empty() {
            return Err(failed.remove(0).1.into());
        }
        if !failed.is_empty() {
            return Err(Error::PartialGroupSend(failed));
        }
        Ok(())
    }

    async fn restore_thread_timer(&mut self, thread: &Thread, content_body: &mut ContentBody) {
        let store_expire_timer = self.store.expire_timer(thread).await.unwrap_or_default();

        if let ContentBody::DataMessage(DataMessage {
            expire_timer: ref mut timer,
            expire_timer_version: ref mut version,
            ..
        }) = content_body
        {
            if timer.is_none() {
                *timer = store_expire_timer.and_then(|(t, _)| if t == 0 { None } else { Some(t) });
                *version = Some(store_expire_timer.map(|(_, v)| v).unwrap_or_default());
            } else {
                // moho: never below the version the caller gave, which it also keeps in the store.
                let next = store_expire_timer.map(|(_, v)| v).unwrap_or_default() + 1;
                *version = Some(version.unwrap_or_default().max(next));
            }
        }
    }

    /// Clears all sessions established with [recipient](ServiceId).
    pub async fn clear_sessions(&self, recipient: &ServiceId) -> Result<(), Error<S::Error>> {
        use libsignal_service::session_store::SessionStoreExt;
        self.store
            .aci_protocol_store()
            .delete_all_sessions(recipient)
            .await?;
        self.store
            .pni_protocol_store()
            .delete_all_sessions(recipient)
            .await?;
        Ok(())
    }

    /// Downloads and decrypts a single attachment.
    /// moho: an attachment whose pointer has no digest but whose plaintext's SHA-256 is known (a file in the history
    /// a phone transfers): downloaded, decrypted, and checked against that hash instead.
    pub async fn get_attachment_by_plaintext_hash(
        &self,
        attachment_pointer: &AttachmentPointer,
        plaintext_sha256: &[u8],
    ) -> Result<Vec<u8>, Error<S::Error>> {
        let mut service = self.identified_push_service();
        let mut attachment_stream = service.get_attachment(attachment_pointer).await?;
        let mut data = read_attachment(&mut attachment_stream.stream, MOST_ATTACHMENT).await?;
        let key: [u8; 64] = attachment_pointer.key().try_into()?;
        let mut data = tokio::task::spawn_blocking(move || decrypt_in_place(key, &mut data).map(|_| data))
            .await
            .expect("decryption in another thread")?;
        if let Some(len) = attachment_pointer.size.and_then(|len| usize::try_from(len).ok()) {
            if len < data.len() {
                data.truncate(len);
            }
        }
        if sha2::Sha256::digest(&data)[..] != *plaintext_sha256 {
            return Err(Error::UnexpectedAttachmentChecksum);
        }
        Ok(data)
    }

    pub async fn get_attachment(
        &self,
        attachment_pointer: &AttachmentPointer,
    ) -> Result<Vec<u8>, Error<S::Error>> {
        let expected_digest = attachment_pointer
            .digest
            .as_ref()
            .ok_or_else(|| Error::UnexpectedAttachmentChecksum)?;

        let mut service = self.identified_push_service();
        let mut attachment_stream = service.get_attachment(attachment_pointer).await?;

        let plaintext_len = attachment_pointer.size.and_then(|len| len.try_into().ok());

        // We need the whole file for the crypto to check out
        let mut ciphertext = read_attachment(&mut attachment_stream.stream, MOST_ATTACHMENT).await?;
        trace!(size_bytes = ciphertext.len(), "downloaded encrypted attachment");

        let digest = sha2::Sha256::digest(&ciphertext);
        if &digest[..] != expected_digest {
            return Err(Error::UnexpectedAttachmentChecksum);
        }

        let key: [u8; 64] = attachment_pointer.key().try_into()?;

        // Offload decryption of large attachments to another thread.
        // Chose arbitrary threshold here.
        const DECRYPT_IN_THREAD_THRESHOLD: usize = 100 * 1024;
        if ciphertext.len() > DECRYPT_IN_THREAD_THRESHOLD {
            ciphertext = tokio::task::spawn_blocking(move || {
                decrypt_in_place(key, &mut ciphertext).map(|_| ciphertext)
            })
            .await
            .expect("decryption in another thread")?;
        } else {
            decrypt_in_place(key, &mut ciphertext)?;
        };

        if let Some(len) = plaintext_len {
            if len < ciphertext.len() {
                // remove padding
                ciphertext.truncate(len);
            }
        }

        Ok(ciphertext)
    }

    /// Gets the metadata of a sticker
    pub async fn sticker_metadata(
        &mut self,
        pack_id: &[u8],
        sticker_id: u32,
    ) -> Result<Option<Sticker>, Error<S::Error>> {
        Ok(self.store.sticker_pack(pack_id).await?.and_then(|pack| {
            pack.manifest
                .stickers
                .iter()
                .find(|&x| x.id == sticker_id)
                .cloned()
        }))
    }

    /// Installs a sticker pack and notifies other registered devices
    pub async fn install_sticker_pack(
        &mut self,
        pack_id: &[u8],
        pack_key: &[u8],
    ) -> Result<(), Error<S::Error>> {
        let sticker_pack_operation = StickerPackOperation {
            pack_id: Some(pack_id.to_vec()),
            pack_key: Some(pack_key.to_vec()),
            r#type: Some(sticker_pack_operation::Type::Install as i32),
        };

        let unidentified_websocket = self.unidentified_websocket().await?;
        download_sticker_pack(
            self.store.clone(),
            unidentified_websocket,
            &sticker_pack_operation,
        )
        .await?;

        // Sync the change with the other devices
        let sync_message = SyncMessage {
            sticker_pack_operation: vec![sticker_pack_operation],
            ..Default::default()
        };

        let timestamp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64;

        self.send_message(self.state.data.service_ids.aci(), sync_message, timestamp)
            .await?;

        Ok(())
    }

    /// Removes an installed sticker pack
    pub async fn remove_sticker_pack(
        &mut self,
        pack_id: &[u8],
        pack_key: &[u8],
    ) -> Result<(), Error<S::Error>> {
        // Sync the change with the other clients
        let sync_message = SyncMessage {
            sticker_pack_operation: vec![StickerPackOperation {
                pack_id: Some(pack_id.to_vec()),
                pack_key: Some(pack_key.to_vec()), // The pack key might not be neccesary in the message
                r#type: Some(sticker_pack_operation::Type::Remove as i32),
            }],
            ..Default::default()
        };

        let timestamp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64;

        self.send_message(self.state.data.service_ids.aci(), sync_message, timestamp)
            .await?;

        self.store.remove_sticker_pack(pack_id).await?;

        Ok(())
    }

    pub async fn send_session_reset(
        &mut self,
        recipient: &ServiceId,
        timestamp: u64,
    ) -> Result<(), Error<S::Error>> {
        trace!(recipient = %recipient.service_id_string(), "resetting session for address");

        let mut store = self.store.aci_protocol_store();

        // Archive all sessions with all receiver devices.
        // Note that the "get_sub_device_sessions" does not include the main device, therefore add it.
        // Note that deleting the session is not equivalent to archiving:
        // If we deleted the session, we would also delete the information on the list of devices the peer has, failing message sending.
        for device in store
            .get_sub_device_sessions(recipient)
            .await?
            .into_iter()
            .chain(vec![*DEFAULT_DEVICE_ID])
        {
            let address = recipient
                .aci()
                .expect("Recipient to be given as ACI")
                .to_protocol_address(device)
                .expect("Could not construct protocol address from recipient");
            if let Some(mut session) = store.load_session(&address).await? {
                session.archive_current_state()?;
                store.store_session(&address, &session).await?;
            }
        }

        // TODO: Signal Android also deletes entries in some sender_key_shared table; we don't have such a table yet.
        // Does not seem necessary though.

        // Send a null message.
        let message = NullMessage::generate(&mut rand::rng());
        self.send_message(*recipient, message, timestamp).await?;

        Ok(())
    }

    /// Records a finished call in the thread with the peer of `event` and tells our other
    /// devices about it, so their call logs agree. Returns the stored content.
    pub async fn send_call_event(
        &mut self,
        event: sync_message::CallEvent,
    ) -> Result<Content, Error<S::Error>> {
        let sync_message = SyncMessage {
            content: Some(SyncContent::CallEvent(event.clone())),
            ..SyncMessage::with_padding(&mut rand::rng())
        };
        self.new_message_sender()
            .await?
            .send_sync_message(sync_message.clone())
            .await?;

        let aci = self.state.data.service_ids.aci();
        // Filed under the start of the call.
        let timestamp = event
            .timestamp
            .and_then(|ts| chrono::Utc.timestamp_millis_opt(ts as i64).single())
            .unwrap_or_else(chrono::Utc::now);
        let content = Content {
            metadata: Metadata {
                sender: aci.into(),
                sender_device: self.state.device_id(),
                destination: aci.into(),
                server_guid: None,
                client_timestamp: timestamp,
                server_timestamp: timestamp,
                needs_receipt: false,
                unidentified_sender: false,
                was_plaintext: false,
                pni_verified: None,
            },
            body: ContentBody::SynchronizeMessage(sync_message),
        };

        let mut identified_websocket = self.identified_websocket(false).await?;
        save_message(
            &mut self.store,
            &mut identified_websocket,
            content.clone(),
            None,
        )
        .await?;
        Ok(content)
    }

    /// Fetches short-lived TURN credentials for 1:1 calls.
    pub async fn calling_relays(&self) -> Result<Vec<TurnServer>, Error<S::Error>> {
        Ok(self
            .identified_websocket(false)
            .await?
            .get_calling_relays()
            .await?)
    }

    fn credentials(&self) -> ServiceCredentials {
        self.state.credentials()
    }

    /// Creates a new message sender.
    async fn new_message_sender(&self) -> Result<MessageSender<S::AciStore>, Error<S::Error>> {
        let identified_websocket = self.identified_websocket(false).await?;
        let unidentified_websocket = self.unidentified_websocket().await?;

        let aci_protocol_store = self.store.aci_protocol_store();
        let aci_identity_keypair = aci_protocol_store.get_identity_key_pair().await?;
        let pni_identity_keypair = self
            .store
            .pni_protocol_store()
            .get_identity_key_pair()
            .await?;

        Ok(MessageSender::new(
            identified_websocket,
            unidentified_websocket,
            self.identified_push_service(),
            self.new_service_cipher_aci(),
            aci_protocol_store,
            self.state.data.service_ids.aci,
            self.state.data.service_ids.pni,
            aci_identity_keypair,
            Some(pni_identity_keypair),
            self.state.device_id(),
        ))
    }

    fn new_service_cipher_aci(&self) -> ServiceCipher<S::AciStore> {
        ServiceCipher::new(
            self.store.aci_protocol_store(),
            self.state
                .service_configuration()
                .unidentified_sender_trust_roots,
            ProtocolAddress::new(
                self.state.data.service_ids.aci().service_id_string(),
                self.state.device_id(),
            ),
        )
    }

    fn new_service_cipher_pni(&self) -> ServiceCipher<S::PniStore> {
        ServiceCipher::new(
            self.store.pni_protocol_store(),
            self.state
                .service_configuration()
                .unidentified_sender_trust_roots,
            ProtocolAddress::new(
                self.state.data.service_ids.pni().service_id_string(),
                self.state.device_id(),
            ),
        )
    }

    /// Returns the title of a thread (contact or group).
    pub async fn thread_title(&self, thread: &Thread) -> Result<String, Error<S::Error>> {
        match thread {
            Thread::Contact(service_id) => {
                let contact = match self.store.contact_by_id(service_id).await {
                    Ok(contact) => contact,
                    Err(error) => {
                        info!(%error, service_id =% service_id.service_id_string(), "error getting contact by id");
                        None
                    }
                };
                Ok(match contact {
                    Some(contact) => contact.name,
                    None => service_id.service_id_string(),
                })
            }
            Thread::Group(id) => match self.store.group(*id).await? {
                Some(group) => Ok(group.title),
                None => Ok("".to_string()),
            },
        }
    }

    /// Returns how this client was registered, either as a primary or secondary device.
    pub fn registration_type(&self) -> RegistrationType {
        if self.state.data.device_name.is_some() {
            RegistrationType::Secondary
        } else {
            RegistrationType::Primary
        }
    }

    /// As a primary device, link a secondary device.
    pub async fn link_secondary(&mut self, secondary: Url) -> Result<(), Error<S::Error>> {
        // XXX: What happens if secondary device? Possible to use static typing to make this method call impossible in that case?
        if self.registration_type() != RegistrationType::Primary {
            return Err(Error::NotPrimaryDevice);
        }

        let credentials = self.credentials();
        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            Some(self.state.data.profile_key),
        );

        account_manager
            .link_device(
                &mut rand::rng(),
                secondary,
                &self.store.aci_protocol_store(),
                &self.store.pni_protocol_store(),
                ProvisioningSecrets {
                    credentials,
                    account_entropy_pool: self
                        .account_entropy_pool()
                        .await?
                        .expect("Primary device to always have an account entropy pool"),
                    ephemeral_backup_key: None,
                    media_root_backup_key: None,
                },
            )
            .await?;
        Ok(())
    }

    /// As a primary device, unlink a secondary device.
    pub async fn unlink_secondary(
        &self,
        device_id: impl TryInto<DeviceId>,
    ) -> Result<(), Error<S::Error>> {
        // secondary devices can only unlink themselves, see `unlink_self`
        if self.registration_type() != RegistrationType::Primary {
            return Err(Error::NotPrimaryDevice);
        }
        self.identified_websocket(false)
            .await?
            .unlink_device(device_id.try_into().map_err(|_| Error::InvalidDeviceId)?)
            .await?;
        Ok(())
    }

    /// As a primary device, list all the devices (including the current device).
    pub async fn devices(&self) -> Result<Vec<DeviceInfo>, Error<S::Error>> {
        let aci_protocol_store = self.store.aci_protocol_store();
        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            Some(self.state.data.profile_key),
        );

        Ok(account_manager.linked_devices(&aci_protocol_store).await?)
    }

    /// Removes this linked device from the account, e.g. before linking again.
    pub async fn unlink_self(&self) -> Result<(), Error<S::Error>> {
        if self.registration_type() == RegistrationType::Primary {
            return Err(Error::NotSecondaryDevice);
        }
        self.identified_websocket(false)
            .await?
            .unlink_device(self.device_id())
            .await?;
        Ok(())
    }

    /// Update the name of this device.
    pub async fn update_device_name(&mut self, name: &str) -> Result<(), Error<S::Error>> {
        let aci = self.state.data.service_ids.aci;
        let aci_protocol_store = self.store.aci_protocol_store();
        let mut account_manager = AccountManager::new(
            self.identified_push_service(),
            self.identified_websocket(false).await?,
            Some(self.state.data.profile_key),
        );
        account_manager
            .update_device_name(
                self.device_id(),
                name,
                aci.into(),
                &aci_protocol_store,
                &mut rng(),
            )
            .await?;
        Ok(())
    }
}

/// Set the timestamp in any DataMessage so it matches its envelope's
fn ensure_data_message_timestamp(content_body: &mut ContentBody, timestamp: u64) {
    match content_body {
        ContentBody::DataMessage(message) => {
            message.timestamp = Some(timestamp);
        }
        ContentBody::EditMessage(EditMessage {
            data_message: Some(data_message),
            ..
        }) => {
            data_message.timestamp = Some(timestamp);
        }
        ContentBody::SynchronizeMessage(SyncMessage {
            content:
                Some(SyncContent::Sent(sync_message::Sent {
                    message: Some(data_message),
                    ..
                })),
            ..
        }) => {
            data_message.timestamp = Some(timestamp);
        }
        _ => (),
    }
}

async fn sync_groups_from_storage_service<S: Store>(
    store: &S,
    push_service: PushService,
    groups_manager: &mut GroupsManager<InMemoryCredentialsCache>,
) -> Result<(), Error<S::Error>> {
    const READ_CHUNK: usize = 100;

    let master_key = store
        .fetch_master_key()
        .await?
        .ok_or(Error::MissingKeyError("master_key".into()))?;
    let storage_key = StorageServiceKey::from_master_key(&master_key);
    let storage = StorageService::new(push_service, storage_key).await?;

    let manifest = storage.manifest().await?;
    let group_ids: Vec<Vec<u8>> = manifest
        .identifiers
        .iter()
        .filter(|id| id.r#type() == manifest_record::identifier::Type::Groupv2)
        .map(|id| id.raw.clone())
        .collect();
    debug!(
        count = group_ids.len(),
        "groups listed in the storage service"
    );

    for chunk in group_ids.chunks(READ_CHUNK) {
        let records = match storage
            .read_items(chunk.to_vec(), Some(&manifest.record_ikm))
            .await
        {
            Ok(records) => records,
            Err(error) => {
                warn!(%error, "failed to read group records from the storage service");
                continue;
            }
        };
        for record in records {
            let Some(storage_record::Record::GroupV2(record)) = record.record else {
                continue;
            };
            if let Err(error) = save_unknown_group(store, groups_manager, &record.master_key).await
            {
                warn!(%error, "failed to fetch group listed in the storage service");
            }
        }
    }
    Ok(())
}

/// Incoming messages keep known groups current, so only unknown ones are fetched.
async fn save_unknown_group<S: Store>(
    store: &S,
    groups_manager: &mut GroupsManager<InMemoryCredentialsCache>,
    master_key_bytes: &[u8],
) -> Result<(), Error<S::Error>> {
    let master_key: GroupMasterKeyBytes = master_key_bytes.try_into()?;
    if store.group(master_key).await?.is_some() || store.is_group_left(master_key).await? {
        return Ok(());
    }
    match groups_manager
        .fetch_encrypted_group(&mut rand::rng(), master_key_bytes)
        .await
    {
        Ok(encrypted_group) => {
            let group = decrypt_group(master_key_bytes, encrypted_group)?;
            store.save_group(master_key, group).await?;
        }
        // The group server refuses groups the account has left or was only invited to.
        Err(libsignal_service::prelude::ServiceError::Unauthorized) => {
            debug!("not a member of a group listed in the storage service");
            store.mark_group_left(master_key).await?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

async fn upsert_group<S: Store>(
    store: &S,
    groups_manager: &mut GroupsManager<InMemoryCredentialsCache>,
    master_key_bytes: &[u8],
    revision: &u32,
) -> Result<Option<Group>, Error<S::Error>> {
    let upsert_group = match store.group(master_key_bytes.try_into()?).await {
        Ok(Some(group)) => {
            debug!("loaded group from local db");
            group.revision < *revision
        }
        Ok(None) => true,
        Err(error) => {
            warn!(%error, "failed to retrieve group from local db");
            true
        }
    };

    if upsert_group {
        debug!("fetching and saving group");
        match groups_manager
            .fetch_encrypted_group(&mut rand::rng(), master_key_bytes)
            .await
        {
            Ok(encrypted_group) => {
                let group = decrypt_group(master_key_bytes, encrypted_group)?;
                if let Err(error) = store.save_group(master_key_bytes.try_into()?, group).await {
                    error!(%error, "failed to save group");
                }
            }
            Err(error) => {
                warn!(%error, "failed to fetch encrypted group")
            }
        }
    }

    Ok(store.group(master_key_bytes.try_into()?).await?)
}

/// Download and decrypt a sticker manifest
async fn download_sticker_pack<C: ContentsStore>(
    mut store: C,
    mut unidentified_websocket: SignalWebSocket<websocket::Unidentified>,
    operation: &StickerPackOperation,
) -> Result<StickerPack, Error<C::ContentsStoreError>> {
    debug!("downloading sticker pack");
    let pack_key = operation.pack_key();
    let pack_id = operation.pack_id();
    let key = derive_key(pack_key)?;

    let mut ciphertext = Vec::new();

    let size_bytes = unidentified_websocket
        .get_sticker_pack_manifest(&hex::encode(pack_id))
        .await?
        .read_to_end(&mut ciphertext)
        .await?;

    trace!(size_bytes, "downloaded encrypted sticker pack manifest");

    decrypt_in_place(key, &mut ciphertext)?;

    let mut sticker_pack_manifest: StickerPackManifest =
        libsignal_service::proto::Pack::decode(ciphertext.as_slice())
            .map_err(ProvisioningError::from)?
            .into();

    for sticker in &mut sticker_pack_manifest.stickers {
        match download_sticker::<C>(&mut unidentified_websocket, pack_id, pack_key, sticker.id)
            .await
        {
            Ok(decrypted_sticker_bytes) => {
                debug!(id = sticker.id, "downloaded sticker");
                sticker.bytes = Some(decrypted_sticker_bytes);
            }
            Err(error) => error!(sticker.id, %error,"failed to download sticker"),
        }
    }

    let sticker_pack = StickerPack {
        id: pack_id.to_vec(),
        key: pack_key.to_vec(),
        manifest: sticker_pack_manifest,
    };

    // save everything in store
    store.add_sticker_pack(&sticker_pack).await?;

    Ok(sticker_pack)
}

/// Downloads and decrypts a single sticker
async fn download_sticker<C: ContentsStore>(
    unidentified_websocket: &mut SignalWebSocket<websocket::Unidentified>,
    pack_id: &[u8],
    pack_key: &[u8],
    sticker_id: u32,
) -> Result<Vec<u8>, Error<C::ContentsStoreError>> {
    let key = derive_key(pack_key)?;

    let mut sticker_stream = unidentified_websocket
        .get_sticker(&hex::encode(pack_id), sticker_id)
        .await?;

    let mut ciphertext = Vec::new();
    let size_bytes = sticker_stream.read_to_end(&mut ciphertext).await?;

    trace!(size_bytes, "downloaded encrypted sticker");

    decrypt_in_place(key, &mut ciphertext)?;

    Ok(ciphertext)
}

/// Save a message into the store.
/// Note that `override_thread` can be used to specify the thread the message will be stored in.
/// This is required when storing outgoing messages, as in this case the appropriate storage place cannot be derived from the message itself.
async fn save_message<S: Store>(
    store: &mut S,
    identified_websocket: &mut websocket::SignalWebSocket<websocket::Identified>,
    message: Content,
    override_thread: Option<Thread>,
) -> Result<(), Error<S::Error>> {
    // derive the thread from the message type
    let thread = override_thread.unwrap_or(Thread::try_from(&message)?);

    // only save DataMessage and SynchronizeMessage (sent)
    let message = match message.body {
        ContentBody::DecryptionErrorMessage(e) => {
            warn!(error = ?e, "was asked to save a DecryptionErrorMessage; this should not happen");
            None
        }
        ContentBody::NullMessage(_) => Some(message),
        ContentBody::DataMessage(
            ref data_message @ DataMessage {
                ref profile_key, ..
            },
        )
        | ContentBody::SynchronizeMessage(SyncMessage {
            content:
                Some(SyncContent::Sent(sync_message::Sent {
                    message:
                        Some(
                            ref data_message @ DataMessage {
                                ref profile_key, ..
                            },
                        ),
                    ..
                })),
            ..
        }) => {
            // update recipient profile key if changed
            if let Some(profile_key_bytes) = profile_key.clone().and_then(|p| p.try_into().ok()) {
                let sender = message.metadata.sender;
                let profile_key = ProfileKey::create(profile_key_bytes);
                debug!(sender = %sender.service_id_string(), "inserting profile key for");

                // Either:
                // - insert a new contact with the profile information
                // - update the contact if the profile key has changed
                // TODO: mark this contact as "created by us" maybe to know whether we should update it or not
                // NOTE: this needs to happen in the background!
                let store_inner = store.clone();
                let websocket_inner = identified_websocket.clone();
                let data_message_inner = data_message.clone();
                tokio::spawn(async move {
                    if let Err(error) = upsert_contact_from_profile(
                        store_inner,
                        websocket_inner,
                        &data_message_inner,
                        sender,
                        profile_key,
                    )
                    .await
                    {
                        error!(%error, "failed to upsert newly seen contact!");
                    }
                });
            }

            // Note: The expire timer fields of data messages are only for contacts.
            // Expire timers are handled for groups via upsert_group due to a revision change.
            if let Thread::Contact(_) = thread {
                let version = data_message.expire_timer_version.unwrap_or(1);
                store
                    .update_expire_timer(
                        &thread,
                        data_message.expire_timer.unwrap_or_default(),
                        version,
                    )
                    .await?;
            }

            match data_message {
                DataMessage {
                    delete:
                        Some(Delete {
                            target_sent_timestamp: Some(ts),
                        }),
                    ..
                } => {
                    // replace an existing message by an empty NullMessage
                    // moho: only its author can take a message back; upstream let anybody in a group blank the kept
                    // copy of another member's.
                    if let Some(mut existing_msg) = store
                        .message(&thread, *ts)
                        .await?
                        .filter(|m| m.metadata.sender == message.metadata.sender)
                    {
                        existing_msg.metadata.sender = Aci::from(Uuid::nil()).into();
                        existing_msg.body = NullMessage::default().into();
                        store.save_message(&thread, existing_msg).await?;
                        debug!(%thread, ts, "message in thread deleted");
                        None
                    } else {
                        warn!(%thread, ts, "could not find message to delete in thread");
                        None
                    }
                }
                _ => Some(message),
            }
        }
        ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(SyncContent::DeleteForMe(ref delete)),
            ..
        }) => {
            // TODO: Conversations, local-only deletes, attachments
            for d in delete.message_deletes.iter().flat_map(|m| &m.messages) {
                let sender = match &d.author {
                    Some(Author::AuthorServiceId(id)) => {
                        ServiceId::parse_from_service_id_string(id)
                    }
                    Some(Author::AuthorServiceIdBinary(id)) => {
                        ServiceId::parse_from_service_id_binary(id)
                    }
                    Some(Author::AuthorE164(_)) => None,
                    None => None,
                };
                let Some(sender) = sender else {
                    tracing::warn!("Could not parse author of delete-for-self message; ignoring.");
                    continue;
                };
                let Some(timestamp) = d.sent_timestamp else {
                    tracing::warn!("Timestamp of delete-for-self message not given; ignoring.");
                    continue;
                };
                let Ok(Some(thread)) = store
                    .thread_for_sender_and_timestamp(&sender, timestamp)
                    .await
                else {
                    tracing::warn!(
                        "Message referenced by delete-for-self message not found; ignoring."
                    );
                    continue;
                };
                // Note: Not marking the message as deleted, like when receiving deletion requests by others.
                // This matches the behavior of Signal Desktop, where the message completely disappears from the timeline.
                let result = store.delete_message(&thread, timestamp).await;
                if !result.is_ok_and(|d| d) {
                    tracing::warn!(
                        "Could not delete message referenced by delete-for-self message; ignoring."
                    );
                }
            }
            None
        }
        ContentBody::EditMessage(EditMessage {
            target_sent_timestamp: Some(_),
            data_message: Some(_),
        })
        | ContentBody::SynchronizeMessage(SyncMessage {
            content:
                Some(SyncContent::Sent(sync_message::Sent {
                    edit_message:
                        Some(EditMessage {
                            target_sent_timestamp: Some(_),
                            data_message: Some(_),
                        }),
                    ..
                })),
            ..
        }) => Some(message),
        // Call signaling is transient; calls are recorded by `CallEvent`s instead.
        ContentBody::CallMessage(_) => None,
        ContentBody::SynchronizeMessage(SyncMessage {
            content: Some(SyncContent::CallEvent(_)),
            ..
        }) => Some(message),
        ContentBody::SynchronizeMessage(msg) => {
            debug!(
                ?msg,
                "skipping saving sync message without interesting fields"
            );
            None
        }
        ContentBody::ReceiptMessage(_) => Some(message),
        ContentBody::TypingMessage(_) => {
            debug!("skipping saving typing message");
            None
        }
        ContentBody::StoryMessage(_) => {
            debug!("skipping story message");
            None
        }
        ContentBody::EditMessage(msg) => {
            debug!(target = ?msg.target_sent_timestamp, "invalid edited");
            None
        }
    };

    if let Some(message) = message {
        store.save_message(&thread, message).await?;
    }

    Ok(())
}

async fn upsert_contact_from_profile<S: Store>(
    mut store: S,
    mut identified_websocket: SignalWebSocket<websocket::Identified>,
    data_message: &DataMessage,
    sender: ServiceId,
    profile_key: ProfileKey,
) -> Result<(), Error<<S as Store>::Error>> {
    if store.contact_by_id(&sender).await?.is_none()
        || store
            .profile_key(&sender)
            .await?
            .is_none_or(|p| p.bytes != profile_key.bytes)
    {
        if let Some(aci) = sender.aci() {
            let sender_uuid: Uuid = aci.into();
            let encrypted_profile = identified_websocket
                .retrieve_profile_by_id(aci, Some(profile_key))
                .await?;
            let profile_cipher = ProfileCipher::new(profile_key);
            let decrypted_profile = profile_cipher.decrypt(encrypted_profile)?;

            let contact = Contact {
                uuid: sender_uuid,
                phone_number: None,
                name: decrypted_profile
                    .name
                    // FIXME: this assumes [firstname] [lastname]
                    .map(|pn| {
                        if let Some(family_name) = pn.family_name {
                            format!("{} {}", pn.given_name, family_name)
                        } else {
                            pn.given_name
                        }
                    })
                    .unwrap_or_default(),
                profile_key: profile_key.bytes.to_vec(),
                expire_timer: data_message.expire_timer.unwrap_or_default(),
                expire_timer_version: data_message.expire_timer_version.unwrap_or(1),
                inbox_position: 0,
                avatar: None,
                verified: Verified::default(),
            };

            info!(%sender_uuid, "saved contact on first sight");
            store.save_contact(&contact).await?;
            store.upsert_profile_key(&sender_uuid, profile_key).await?;
        } else {
            debug!("not storing profile for PNI contact");
        }
    }
    Ok(())
}

async fn set_account_attributes<S: Store>(
    account_manager: &mut AccountManager,
    store: &S,
    data: &RegistrationData,
) -> Result<(), Error<S::Error>> {
    trace!("setting account attributes");

    let pni_registration_id = data.pni_registration_id.ok_or(Error::RelinkNecessary)?;

    let name = if let Some(device_name) = data.device_name() {
        let aci_key_pair = store.aci_protocol_store().get_identity_key_pair().await?;
        let mut rng = rng();
        Some(encrypt_device_name(
            &mut rng,
            device_name,
            aci_key_pair.identity_key(),
        )?)
    } else {
        None
    };

    account_manager
        .set_account_attributes(AccountAttributes {
            fetches_messages: true,
            registration_id: data.registration_id,
            pni_registration_id,
            name,
            registration_lock: None,
            unidentified_access_key: Some(data.profile_key.derive_access_key().to_vec()),
            unrestricted_unidentified_access: false,
            capabilities: Some(DeviceCapabilities {
                storage: true,
                transfer: false,
                attachment_backfill: false,
                spqr: true,
                profiles_v2: false,
                username_change_sync_message: true,
            }),
            discoverable_by_phone_number: true,
            recovery_password: None,
            video: false,
            voice: false,
        })
        .await?;

    trace!("done setting account attributes");
    Ok(())
}

async fn register_pre_keys<S: Store>(
    store: &S,
    account_manager: &mut AccountManager,
) -> Result<(), Error<S::Error>> {
    trace!("registering pre keys");

    account_manager
        .update_pre_key_bundle(&mut store.aci_protocol_store(), ServiceIdKind::Aci, true)
        .await?;

    account_manager
        .update_pre_key_bundle(&mut store.pni_protocol_store(), ServiceIdKind::Pni, true)
        .await?;

    trace!("registered pre keys");
    Ok(())
}

/// moho: the most of an attachment that is read. Signal itself takes files of about 100 MB.
const MOST_ATTACHMENT: u64 = 256 * 1024 * 1024;

/// moho: an attachment's bytes, up to a limit. What the message says its size is (up to 4 GB, on the sender's word) is
/// not set aside beforehand.
async fn read_attachment(stream: impl futures::io::AsyncRead + Unpin, most: u64) -> std::io::Result<Vec<u8>> {
    let mut held = Vec::new();
    stream.take(most + 1).read_to_end(&mut held).await?;
    if held.len() as u64 > most {
        return Err(std::io::Error::other("the file is larger than Signal takes"));
    }
    Ok(held)
}
