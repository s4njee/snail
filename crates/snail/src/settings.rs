//! The theme preference, persisted through the shared settings store (plan.md E1.12 / E2.7).

use gpui_kit::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use snail_core::activity::CpuUse;
use snail_core::archive::pack::PackCodec;
use snail_core::paths::Paths;
use snail_core::settings::SettingsStore;
use snail_core::store::OfflineHistory;

use crate::style::{self, ThemePref};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Section {
    #[serde(default)]
    mode: ThemePref,
}

/// The settings store, remembered so a later save needs no plumbing.
struct ThemeSettings(SettingsStore);
impl Global for ThemeSettings {}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct ReaderSection {
    #[serde(default)]
    prefer_plain: bool,
    #[serde(default)]
    always_load_images_from: BTreeSet<String>,
}

/// Experimental features, each off until switched on in Settings → Advanced (backlog E21).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct ExperimentalSection {
    /// E21: a month picker on the mail list, and browsing mail by month.
    #[serde(default)]
    mail_by_month: bool,
}

/// Settings → Feeds (backlog-rss M2: the workspace is no longer experimental).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedsSettings {
    /// The Feeds workspace and its titlebar button. On unless switched off.
    #[serde(default = "default_true")]
    pub show: bool,
    /// Feed unread counts join mail's in the Dock and taskbar badge (R7.2). Off: mail only.
    #[serde(default)]
    pub in_badge: bool,
    /// Pictures in articles load (decision 2). Each feed can still turn its own off.
    #[serde(default = "default_true")]
    pub load_images: bool,
    /// The most downloaded episodes may take, in GB (R8.3). `0`: no limit.
    #[serde(default = "default_episode_limit_gb")]
    pub episode_limit_gb: u32,
    /// A downloaded episode is removed once it has been played to the end (R8.3).
    #[serde(default)]
    pub remove_played: bool,
    /// The episode player's speed in percent (R8.2), kept between episodes.
    #[serde(default = "default_speed_percent")]
    pub playback_speed_percent: u32,
}

fn default_speed_percent() -> u32 {
    100
}

fn default_episode_limit_gb() -> u32 {
    5
}

impl FeedsSettings {
    /// The player's speed, 1.0 being normal.
    pub fn playback_speed(&self) -> f32 {
        (self.playback_speed_percent.clamp(50, 300) as f32) / 100.0
    }

    /// The episode limit in bytes, if there is one.
    pub fn episode_limit_bytes(&self) -> Option<u64> {
        (self.episode_limit_gb > 0).then(|| u64::from(self.episode_limit_gb) * 1_000_000_000)
    }
}

impl Default for FeedsSettings {
    fn default() -> Self {
        Self {
            show: true,
            in_badge: false,
            load_images: true,
            episode_limit_gb: default_episode_limit_gb(),
            remove_played: false,
            playback_speed_percent: default_speed_percent(),
        }
    }
}

/// The Feeds settings, read once and kept live, since views ask on every render.
struct FeedsState(FeedsSettings);
impl Global for FeedsState {}

/// The experimental switches, read once and kept live, since views ask on every render.
struct ExperimentalState(ExperimentalSection);
impl Global for ExperimentalState {}

/// The live preference.
pub struct ThemeState {
    pub pref: ThemePref,
}
impl Global for ThemeState {}

pub fn load(paths: &Paths) -> ThemePref {
    SettingsStore::new(paths).load::<Section>("theme").mode
}

pub fn install(store: SettingsStore, pref: ThemePref, cx: &mut App) {
    cx.set_global(ExperimentalState(store.load("experimental")));
    cx.set_global(FeedsState(store.load("feeds")));
    cx.set_global(ThemeSettings(store));
    cx.set_global(ThemeState { pref });
    style::apply(pref, cx);
}

pub fn pref(cx: &App) -> ThemePref {
    cx.global::<ThemeState>().pref
}

/// Change the preference: persist it, then apply it live.
pub fn set(pref: ThemePref, cx: &mut App) {
    cx.global_mut::<ThemeState>().pref = pref;
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("theme", &Section { mode: pref }) {
        log::warn!("could not save the theme preference: {error}");
    }
    style::apply(pref, cx);
}

/// Whether "browse mail by month" (E21, experimental) is switched on. Off by default.
pub fn mail_by_month(cx: &App) -> bool {
    cx.try_global::<ExperimentalState>()
        .is_some_and(|state| state.0.mail_by_month)
}

pub fn set_mail_by_month(on: bool, cx: &mut App) {
    let mut section = cx
        .try_global::<ExperimentalState>()
        .map(|state| state.0)
        .unwrap_or_default();
    section.mail_by_month = on;
    cx.set_global(ExperimentalState(section));
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("experimental", &section) {
        log::warn!("could not save the experimental settings: {error}");
    }
}

/// Whether the Feeds workspace is shown. On by default.
pub fn feeds_enabled(cx: &App) -> bool {
    feeds(cx).show
}

pub fn feeds(cx: &App) -> FeedsSettings {
    cx.try_global::<FeedsState>()
        .map(|state| state.0)
        .unwrap_or_default()
}

pub fn set_feeds(value: FeedsSettings, cx: &mut App) {
    cx.set_global(FeedsState(value));
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("feeds", &value) {
        log::warn!("could not save the feeds settings: {error}");
    }
}

pub fn body_preference(cx: &App) -> snail_core::mime::BodyPreference {
    if cx
        .global::<ThemeSettings>()
        .0
        .load::<ReaderSection>("reader")
        .prefer_plain
    {
        snail_core::mime::BodyPreference::Plain
    } else {
        snail_core::mime::BodyPreference::Html
    }
}

pub fn toggle_body_preference(cx: &mut App) -> snail_core::mime::BodyPreference {
    let store = cx.global::<ThemeSettings>().0.clone();
    let mut reader = store.load::<ReaderSection>("reader");
    reader.prefer_plain = !reader.prefer_plain;
    if let Err(error) = store.save("reader", &reader) {
        log::warn!("could not save the reading preference: {error}");
    }
    if reader.prefer_plain {
        snail_core::mime::BodyPreference::Plain
    } else {
        snail_core::mime::BodyPreference::Html
    }
}

/// Mail settings. `signature` is retained as a migration fallback for stores written before the
/// per-account E14 settings surface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct MailSection {
    #[serde(default)]
    signature: String,
    #[serde(default)]
    signatures: BTreeMap<String, String>,
    #[serde(default = "default_undo_seconds")]
    undo_send_seconds: u64,
}

impl Default for MailSection {
    fn default() -> Self {
        Self {
            signature: String::new(),
            signatures: BTreeMap::new(),
            undo_send_seconds: default_undo_seconds(),
        }
    }
}

fn default_undo_seconds() -> u64 {
    10
}

pub fn signature_for(address: Option<&str>, cx: &App) -> Option<String> {
    let mail = cx.global::<ThemeSettings>().0.load::<MailSection>("mail");
    let value = address
        .map(sender_key)
        .and_then(|address| mail.signatures.get(&address).cloned())
        .unwrap_or(mail.signature);
    if value.trim().is_empty() {
        None
    } else {
        Some(value)
    }
}

pub fn set_signature(address: &str, signature: String, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    let mut mail = store.load::<MailSection>("mail");
    mail.signatures.insert(sender_key(address), signature);
    if let Err(error) = store.save("mail", &mail) {
        log::warn!("could not save the account signature: {error}");
    }
}

pub fn undo_send_seconds(cx: &App) -> u64 {
    cx.global::<ThemeSettings>()
        .0
        .load::<MailSection>("mail")
        .undo_send_seconds
        .clamp(0, 300)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneralSettings {
    #[serde(default = "default_check_minutes")]
    pub check_interval_minutes: u32,
    #[serde(default)]
    pub load_remote_images: bool,
    #[serde(default = "default_true")]
    pub group_by_thread: bool,
    #[serde(default = "default_undo_seconds")]
    pub undo_send_seconds: u64,
}

impl Default for GeneralSettings {
    fn default() -> Self {
        Self {
            check_interval_minutes: default_check_minutes(),
            load_remote_images: false,
            group_by_thread: true,
            undo_send_seconds: default_undo_seconds(),
        }
    }
}

fn default_check_minutes() -> u32 {
    5
}

fn default_true() -> bool {
    true
}

pub fn general(cx: &App) -> GeneralSettings {
    let store = &cx.global::<ThemeSettings>().0;
    let mut general = store.load::<GeneralSettings>("general");
    // Preserve an older undo-send choice until the General pane is saved once.
    let legacy = store.load::<MailSection>("mail").undo_send_seconds;
    if !store.file("general").exists() {
        general.undo_send_seconds = legacy;
    }
    general
}

pub fn set_general(value: GeneralSettings, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("general", &value) {
        log::warn!("could not save general settings: {error}");
    }
    let mut mail = store.load::<MailSection>("mail");
    mail.undo_send_seconds = value.undo_send_seconds;
    if let Err(error) = store.save("mail", &mail) {
        log::warn!("could not update undo-send compatibility setting: {error}");
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AccountSyncSection {
    #[serde(default)]
    cadence_minutes: BTreeMap<String, u32>,
}

pub fn account_sync_minutes(address: &str, cx: &App) -> u32 {
    cx.global::<ThemeSettings>()
        .0
        .load::<AccountSyncSection>("account-sync")
        .cadence_minutes
        .get(&sender_key(address))
        .copied()
        .unwrap_or_else(|| general(cx).check_interval_minutes)
}

pub fn set_account_sync_minutes(address: &str, minutes: u32, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    let mut section = store.load::<AccountSyncSection>("account-sync");
    section.cadence_minutes.insert(sender_key(address), minutes);
    if let Err(error) = store.save("account-sync", &section) {
        log::warn!("could not save account sync cadence: {error}");
    }
}

/// How much of each Gmail account is kept offline (backlog E20.1), by account address. Stored
/// as raw JSON values so one unreadable entry falls back to the default on its own.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct OfflineHistorySection {
    #[serde(default)]
    accounts: BTreeMap<String, serde_json::Value>,
}

pub fn offline_history(address: &str, cx: &App) -> OfflineHistory {
    offline_history_in(
        &cx.global::<ThemeSettings>()
            .0
            .load::<OfflineHistorySection>("offline-history"),
        address,
    )
}

fn offline_history_in(section: &OfflineHistorySection, address: &str) -> OfflineHistory {
    section
        .accounts
        .get(&sender_key(address))
        .map(OfflineHistory::from_json)
        .unwrap_or_default()
}

pub fn set_offline_history(address: &str, value: OfflineHistory, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    let mut section = store.load::<OfflineHistorySection>("offline-history");
    match serde_json::to_value(value) {
        Ok(json) => {
            section.accounts.insert(sender_key(address), json);
        }
        Err(error) => {
            log::warn!("could not encode offline history: {error}");
            return;
        }
    }
    if let Err(error) = store.save("offline-history", &section) {
        log::warn!("could not save offline history: {error}");
    }
}

/// How stored mail is compressed (backlog E23.1, E24.3). Tagged by codec; an unknown codec or an
/// out-of-range level reads as the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "codec", rename_all = "snake_case")]
pub enum StorageCodec {
    Zstd {
        level: i32,
    },
    /// Smallest: xz (LZMA2) for monthly packs only. Loose objects, which are opened most and
    /// rewritten soonest, stay zstd at the Balanced level.
    Xz {
        preset: u32,
        #[serde(default)]
        extreme: bool,
    },
}

impl StorageCodec {
    pub const FASTER: Self = Self::Zstd { level: 3 };
    pub const BALANCED: Self = Self::Zstd {
        level: snail_core::cache::DEFAULT_LEVEL,
    };
    pub const SMALLER: Self = Self::Zstd { level: 19 };
    pub const SMALLEST: Self = Self::Xz {
        preset: 9,
        extreme: false,
    };

    /// The zstd level loose objects are written at.
    pub fn loose_level(self) -> i32 {
        match self {
            Self::Zstd { level } => level,
            Self::Xz { .. } => snail_core::cache::DEFAULT_LEVEL,
        }
    }

    /// The codec monthly packs are written with.
    pub fn pack_codec(self) -> PackCodec {
        match self {
            Self::Zstd { level } => PackCodec::Zstd { level },
            Self::Xz { preset, extreme } => PackCodec::Xz { preset, extreme },
        }
    }

    pub fn is_valid(self) -> bool {
        match self {
            Self::Zstd { level } => (1..=19).contains(&level),
            Self::Xz { preset, .. } => preset <= 9,
        }
    }

    /// The named choice this is, or `None` for Custom. Any xz setting is Smallest.
    pub fn preset(self) -> Option<&'static str> {
        match self {
            Self::FASTER => Some("Faster"),
            Self::BALANCED => Some("Balanced"),
            Self::SMALLER => Some("Smaller"),
            Self::Xz { .. } => Some("Smallest"),
            _ => None,
        }
    }
}

impl Default for StorageCodec {
    fn default() -> Self {
        Self::BALANCED
    }
}

/// Settings → Storage (E20.5, E23.1). Balanced (zstd 9) unless changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageSettings {
    #[serde(default)]
    pub codec: StorageCodec,
}

impl StorageSettings {
    fn checked(self) -> Self {
        if self.codec.is_valid() {
            self
        } else {
            Self::default()
        }
    }

    pub fn level(self) -> i32 {
        self.codec.loose_level()
    }
}

/// Read from the settings directory before the app starts, so the store opens at the right
/// level.
pub fn load_storage(paths: &Paths) -> StorageSettings {
    SettingsStore::new(paths)
        .load::<StorageSettings>("storage")
        .checked()
}

pub fn storage(cx: &App) -> StorageSettings {
    cx.global::<ThemeSettings>()
        .0
        .load::<StorageSettings>("storage")
        .checked()
}

pub fn set_storage(value: StorageSettings, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("storage", &value) {
        log::warn!("could not save storage settings: {error}");
    }
}

/// The Compression window's controls (backlog E26.4, E26.5, E26.7), in the `compression`
/// section. Applied to the background worker as soon as they change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressionSettings {
    #[serde(default)]
    pub cpu: CpuUse,
    #[serde(default = "default_true")]
    pub low_on_battery: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub hide_subjects: bool,
}

impl Default for CompressionSettings {
    fn default() -> Self {
        Self {
            cpu: CpuUse::Balanced,
            low_on_battery: true,
            paused: false,
            hide_subjects: false,
        }
    }
}

impl CompressionSettings {
    pub fn control(self) -> snail_core::activity::Control {
        snail_core::activity::Control {
            paused: self.paused,
            cpu: self.cpu,
            low_on_battery: self.low_on_battery,
        }
    }
}

/// Read before the app starts, so the worker begins with the user's controls.
pub fn load_compression(paths: &Paths) -> CompressionSettings {
    SettingsStore::new(paths).load::<CompressionSettings>("compression")
}

pub fn compression(cx: &App) -> CompressionSettings {
    cx.global::<ThemeSettings>()
        .0
        .load::<CompressionSettings>("compression")
}

/// Save and apply at once: no restart.
pub fn set_compression(value: CompressionSettings, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("compression", &value) {
        log::warn!("could not save compression settings: {error}");
    }
    snail_core::activity::set_control(value.control());
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PassphrasePolicy {
    #[default]
    Session,
    Keychain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgpSettings {
    #[serde(default)]
    pub passphrase_policy: PassphrasePolicy,
    #[serde(default)]
    pub sign_by_default: bool,
    #[serde(default)]
    pub encrypt_by_default: bool,
    #[serde(default)]
    pub wkd_discovery: bool,
}

impl Default for PgpSettings {
    fn default() -> Self {
        Self {
            passphrase_policy: PassphrasePolicy::Session,
            sign_by_default: false,
            encrypt_by_default: false,
            wkd_discovery: false,
        }
    }
}

pub fn pgp(cx: &App) -> PgpSettings {
    cx.global::<ThemeSettings>().0.load::<PgpSettings>("pgp")
}

pub fn set_pgp(value: PgpSettings, cx: &mut App) {
    let store = cx.global::<ThemeSettings>().0.clone();
    if let Err(error) = store.save("pgp", &value) {
        log::warn!("could not save PGP settings: {error}");
    }
}

fn sender_key(sender: &str) -> String {
    sender.trim().to_ascii_lowercase()
}

pub fn always_load_images_from(sender: &str, cx: &App) -> bool {
    let sender = sender_key(sender);
    !sender.is_empty()
        && cx
            .global::<ThemeSettings>()
            .0
            .load::<ReaderSection>("reader")
            .always_load_images_from
            .contains(&sender)
}

pub fn allow_images_from(sender: &str, cx: &mut App) {
    let sender = sender_key(sender);
    if sender.is_empty() {
        return;
    }
    let store = cx.global::<ThemeSettings>().0.clone();
    let mut reader = store.load::<ReaderSection>("reader");
    reader.always_load_images_from.insert(sender);
    if let Err(error) = store.save("reader", &reader) {
        log::warn!("could not save the remote-image allowance: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        OfflineHistory, OfflineHistorySection, ReaderSection, StorageCodec, StorageSettings,
        offline_history_in, sender_key,
    };

    #[test]
    fn sender_keys_are_case_insensitive_and_trimmed() {
        assert_eq!(sender_key(" News@Example.COM "), "news@example.com");
    }

    #[test]
    fn reader_settings_round_trip() {
        let value = ReaderSection {
            prefer_plain: true,
            always_load_images_from: ["news@example.com".into()].into_iter().collect(),
        };
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<ReaderSection>(&json).unwrap(), value);
    }

    #[test]
    fn offline_history_is_per_account_and_defaults_to_thirty_days() {
        // Missing section, valid entries, and an unreadable one (E20.1).
        let section: OfflineHistorySection = serde_json::from_str(
            r#"{"accounts": {"me@gmail.com": "all", "work@x.com": "forever",
                             "old@x.com": {"recent_days": 90}}}"#,
        )
        .unwrap();
        assert_eq!(
            offline_history_in(&section, " Me@Gmail.com"),
            OfflineHistory::All
        );
        assert_eq!(
            offline_history_in(&section, "work@x.com"),
            OfflineHistory::RecentDays(30)
        );
        assert_eq!(
            offline_history_in(&section, "old@x.com"),
            OfflineHistory::RecentDays(90)
        );
        assert_eq!(
            offline_history_in(&OfflineHistorySection::default(), "new@x.com"),
            OfflineHistory::RecentDays(30)
        );
        assert_eq!(
            serde_json::from_str::<StorageSettings>("{}").unwrap(),
            StorageSettings::default()
        );
        assert_eq!(StorageSettings::default().level(), 9);
        let custom: StorageSettings =
            serde_json::from_str(r#"{"codec":{"codec":"zstd","level":12}}"#).unwrap();
        assert_eq!((custom.level(), custom.codec.preset()), (12, None));
        assert_eq!(StorageCodec::SMALLER.preset(), Some("Smaller"));
        // Out of range, or a codec this build does not know: the default.
        let wild: StorageSettings =
            serde_json::from_str(r#"{"codec":{"codec":"zstd","level":99}}"#).unwrap();
        assert_eq!(wild.checked(), StorageSettings::default());
        let xz: StorageSettings =
            serde_json::from_str(r#"{"codec":{"codec":"xz","preset":7}}"#).unwrap();
        assert_eq!(
            (xz.level(), xz.codec.pack_codec(), xz.codec.preset()),
            (
                9,
                snail_core::archive::pack::PackCodec::Xz {
                    preset: 7,
                    extreme: false
                },
                Some("Smallest")
            )
        );
        let wild: StorageSettings =
            serde_json::from_str(r#"{"codec":{"codec":"xz","preset":12}}"#).unwrap();
        assert_eq!(wild.checked(), StorageSettings::default());
        assert!(
            serde_json::from_str::<StorageSettings>(r#"{"codec":{"codec":"brotli"}}"#).is_err()
        );
    }
}
