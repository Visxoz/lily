use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::i18n::tr;

mod account;
mod blocked;
mod episodes;
mod files;
mod history;
mod lyrics_picks;
mod pages;
mod pins;
mod radar;
mod replay;
mod searches;
mod session;

pub use account::{
    load_home, load_library, load_visitor, remove_account_data, renewal_due, save_home,
    save_library, save_renewal, save_visitor, time_left,
};
pub use blocked::{Blocked, Listed};
pub use episodes::Episodes;
pub use files::{
    EPISODES_SAVES, HISTORY_SAVES, LYRICS_PICKS_SAVES, SESSION_SAVES, data_dir, move_data_dir,
    partial, prune, remove_old_cookie, touch, write_atomic, write_atomic_parts,
};
pub(crate) use files::{read_json, read_json_within, save_json};
pub use history::History;
pub use lyrics_picks::{LyricsPicks, MAX_TENTHS, Pick};
pub use pages::{
    keeps_page, kept_alike, load_page, page_ticket, save_page, sweep_pages, worth_saving,
};
pub use pins::Pins;
pub use radar::Radar;
pub use replay::{Plays, Replay, Summary};
pub use searches::Searches;
pub use session::Session;

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

/// Names Lily, as any JSON object would read as settings.
#[derive(Serialize, Deserialize)]
struct Backup<S> {
    app: String,
    version: u32,
    settings: S,
}

/// A settings file's fields, each read on its own.
pub type Fields = serde_json::Map<String, serde_json::Value>;

const BACKUP_APP: &str = "Lily";
const BACKUP_VERSION: u32 = 1;
const BACKUP_MAX: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}

/// How much of a stream to ask for. Low and Normal cap the bitrate, for
/// metered connections; High takes the best YouTube offers, which is 256
/// kbps when signed in with Premium. Ordered worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Low,
    Normal,
    #[default]
    High,
}

impl Quality {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            0 => Quality::Low,
            1 => Quality::Normal,
            _ => Quality::High,
        }
    }

    /// The highest bitrate wanted, in kbps, or `None` for the best there
    /// is. YouTube's Opus streams come at about 50, 70 and 130 kbps.
    pub fn max_kbps(self) -> Option<u64> {
        match self {
            Quality::Low => Some(64),
            Quality::Normal => Some(192),
            Quality::High => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Look {
    Dark,
    Light,
    #[default]
    Black,
    /// Light or Black as Windows' app mode is.
    System,
}

impl Look {
    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Look::Light,
            2 => Look::Black,
            3 => Look::System,
            _ => Look::Dark,
        }
    }

    /// The look drawn, never System.
    pub fn shown(self) -> Look {
        self.resolve(crate::platform::apps_light)
    }

    /// Asks `system_light` only for System, so other looks cost nothing.
    fn resolve(self, system_light: impl FnOnce() -> bool) -> Look {
        match self {
            Look::System if system_light() => Look::Light,
            Look::System => Look::Black,
            look => look,
        }
    }
}

/// The orchid of Lily's icon.
pub const LILY: u32 = 0xd65db1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    #[default]
    Lily,
    Red,
    Orange,
    Green,
    Teal,
    Blue,
    Purple,
    Pink,
    Artwork,
}

impl Accent {
    /// In the order the Settings dialog offers them, which is their index.
    pub const ALL: [Self; 9] = [
        Accent::Lily,
        Accent::Red,
        Accent::Orange,
        Accent::Green,
        Accent::Teal,
        Accent::Blue,
        Accent::Purple,
        Accent::Pink,
        Accent::Artwork,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Accent::Lily => "Lily",
            Accent::Red => tr!("Red"),
            Accent::Orange => tr!("Orange"),
            Accent::Green => tr!("Green"),
            Accent::Teal => tr!("Teal"),
            Accent::Blue => tr!("Blue"),
            Accent::Purple => tr!("Purple"),
            Accent::Pink => tr!("Pink"),
            Accent::Artwork => tr!("From the artwork"),
        }
    }

    /// The colour as `0xRRGGBB`, or `None` for the artwork's, which changes
    /// with the song.
    pub fn rgb(self) -> Option<u32> {
        match self {
            Accent::Lily => Some(LILY),
            Accent::Red => Some(0xff0033),
            Accent::Orange => Some(0xff6a13),
            Accent::Green => Some(0x1db954),
            Accent::Teal => Some(0x00a89d),
            Accent::Blue => Some(0x3d7bff),
            Accent::Purple => Some(0x9b5cff),
            Accent::Pink => Some(0xf0458f),
            Accent::Artwork => None,
        }
    }

    pub fn index(self) -> i32 {
        self as i32
    }

    pub fn from_index(i: i32) -> Self {
        usize::try_from(i)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or_default()
    }
}

/// The crossfade lengths Settings offers, in seconds.
pub const CROSSFADE_SECS: [f32; 9] = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 12.0];

/// The audio cache's sizes Settings offers, in MB of a million bytes.
pub const AUDIO_CACHE_MB: [u32; 7] = [20, 40, 100, 250, 500, 1000, 2000];
/// About a hundred songs.
pub const DEFAULT_AUDIO_CACHE_MB: u32 = 500;

/// Radios' longest songs Settings offers, in minutes, 0 for any.
pub const RADIO_MINUTES: [u32; 5] = [0, 5, 8, 10, 15];

/// How long a play must be heard to count, as Settings offers, in seconds.
pub const PLAY_COUNT_SECS: [u32; 3] = [10, 30, 60];
const DEFAULT_PLAY_COUNT_SECS: u32 = 30;

/// One of those sizes in bytes.
pub const fn mb_bytes(mb: u32) -> u64 {
    mb as u64 * 1_000_000
}

/// A saved list's entries that read, one by one, so one that won't loses only itself.
fn each_read<T: serde::de::DeserializeOwned>(
    stored: Vec<serde_json::Value>,
) -> impl Iterator<Item = T> {
    stored
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub volume: f32,
    pub muted: bool,
    #[serde(deserialize_with = "normalise_level")]
    pub normalise: crate::audio::Normalise,
    pub discord: bool,
    pub autoplay: bool,
    /// Radios and autoplay leave out longer songs; 0 for no limit.
    #[serde(deserialize_with = "radio_minutes")]
    pub radio_max_minutes: u32,
    /// Radios and autoplay leave out videos.
    pub radio_songs_only: bool,
    /// Report songs played to the signed-in account's YouTube history.
    pub youtube_history: bool,
    /// Plays go to neither this PC's history nor YouTube's; scrobbling
    /// carries on.
    pub history_paused: bool,
    /// Seconds a song must be heard, or half a shorter one, before its play
    /// reaches Listen again.
    #[serde(deserialize_with = "play_counts_after")]
    pub play_counts_after: u32,
    pub rating_buttons: bool,
    pub shuffle: bool,
    /// Shuffle with recommended tracks mixed in; a kind of shuffle, so it
    /// goes off with it.
    pub smart_shuffle: bool,
    pub repeat: i32,
    pub sidebar_collapsed: bool,
    pub quality: Quality,
    /// In place of `quality` while Windows says the connection is metered;
    /// none for the same.
    pub metered_quality: Option<Quality>,
    /// The signed-in account has been served Premium formats, so songs
    /// without them, such as music videos, never mark it as not Premium.
    pub premium_account: bool,
    /// The signed-in account was taken as without Premium, so songs start
    /// on the free stream at once while a background check confirms it.
    pub no_premium: bool,
    pub crossfade: bool,
    pub crossfade_secs: f32,
    /// Blends tracks by their sound, in place of the crossfade.
    pub automix: bool,
    /// A song chosen while another plays fades in over a moment, rather than cutting.
    pub fade_on_skip: bool,
    /// Pauses as the device playing is unplugged, rather than carrying on
    /// through the default.
    pub pause_on_unplug: bool,
    /// Playback speed, keeping the pitch.
    pub speed: f32,
    /// How much of the songs played lately is kept to play again offline.
    #[serde(deserialize_with = "audio_cache_size")]
    pub audio_cache_mb: u32,
    /// Closing the window leaves the app playing in the tray.
    pub close_to_tray: bool,
    pub check_updates: bool,
    pub equaliser: bool,
    /// Each band's gain in dB, kept while the equaliser is off.
    #[serde(deserialize_with = "equaliser_gains")]
    pub equaliser_gains: crate::audio::eq::Gains,
    /// The user's own presets, oldest first, offered after the built-in ones.
    #[serde(deserialize_with = "eq_presets")]
    pub equaliser_presets: Vec<EqPreset>,
    /// AutoEq's corrections by output device, oldest first; this PC's own.
    #[serde(deserialize_with = "headphones")]
    pub headphones: Vec<Headphones>,
    pub crossfeed: bool,
    pub mono: bool,
    /// From -1, the left side alone, to 1, the right.
    pub balance: f32,
    pub reverb: crate::audio::Reverb,
    pub look: Look,
    pub accent: Accent,
    /// A language of `i18n::CODES` or "en", or empty to follow Windows; read
    /// at startup.
    pub language: String,
    /// Library's albums by artist rather than as YouTube Music sorts them.
    pub albums_by_artist: bool,
    /// The full player plays the song's Spotify Canvas or its album's Apple
    /// Music motion cover, where there is one.
    pub animated_art: bool,
    /// Asks the translation services for lyrics without their own; renamed
    /// from `lyrics_translation` so sending lines away is a fresh choice.
    pub lyrics_translations: bool,
    /// Likewise their romanisation.
    pub lyrics_romanisation: bool,
    pub window: Option<WindowGeometry>,
    /// Where the mini player was last put, in physical pixels.
    pub mini_position: Option<(i32, i32)>,
    /// Where the user's own music is, shown under Local files.
    pub local_folders: Vec<PathBuf>,
    /// A song the folders hold as a FLAC file plays from it, in place of YouTube's.
    pub own_flacs: bool,
    /// The output device chosen, or `None` to follow Windows' default.
    pub output_device: Option<OutputDevice>,
    /// The signed-in account's picture, shown at once on the next start.
    pub account_photo: Option<String>,
    /// Songs, albums, playlists and artists pinned to Library, first pinned
    /// first, for every account on this PC; its playlists lead the sidebar.
    pub pinned: Pins,
    /// Artists whose songs play only when chosen, for every account on this
    /// PC; YouTube is never told.
    pub blocked_artists: Blocked,
    /// Leaves out the artists a community list names as making AI music.
    pub block_ai: bool,
}

/// Older versions kept `normalise` as on or off, which is Normal or Off.
fn normalise_level<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<crate::audio::Normalise, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Old(bool),
        Level(crate::audio::Normalise),
    }
    Ok(match Stored::deserialize(d)? {
        Stored::Old(true) => crate::audio::Normalise::Normal,
        Stored::Old(false) => crate::audio::Normalise::Off,
        Stored::Level(level) => level,
    })
}

/// A size Settings doesn't offer, as from a hand edit, is the default.
fn audio_cache_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let mb = u32::deserialize(d)?;
    Ok(if AUDIO_CACHE_MB.contains(&mb) {
        mb
    } else {
        DEFAULT_AUDIO_CACHE_MB
    })
}

/// A length Settings doesn't offer is no limit.
fn radio_minutes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let minutes = u32::deserialize(d)?;
    Ok(if RADIO_MINUTES.contains(&minutes) {
        minutes
    } else {
        0
    })
}

/// A delay Settings doesn't offer is the default.
fn play_counts_after<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let secs = u32::deserialize(d)?;
    Ok(if PLAY_COUNT_SECS.contains(&secs) {
        secs
    } else {
        DEFAULT_PLAY_COUNT_SECS
    })
}

/// Older versions had six bands, which are carried over to the ten by
/// interpolating in log-frequency between their centres, to the whole dB
/// the sliders step in, so the old presets land on the new ones.
fn equaliser_gains<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<crate::audio::eq::Gains, D::Error> {
    use crate::audio::eq::BANDS;
    const OLD: [f64; 6] = [60.0, 150.0, 400.0, 1_000.0, 2_400.0, 15_000.0];
    let gains = Vec::<f32>::deserialize(d)?;
    if let Ok(gains) = gains.as_slice().try_into() {
        return Ok(gains);
    }
    let old: [f32; 6] = gains.as_slice().try_into().map_err(|_| {
        serde::de::Error::invalid_length(gains.len(), &"ten gains, or six from older versions")
    })?;
    Ok(BANDS.map(|hz| {
        let db = match OLD.partition_point(|&c| c <= hz) {
            0 => old[0],
            6 => old[5],
            i => {
                let t = ((hz / OLD[i - 1]).ln() / (OLD[i] / OLD[i - 1]).ln()) as f32;
                old[i - 1] + (old[i] - old[i - 1]) * t
            }
        };
        // Adding 0 turns a rounded -0 into 0.
        db.round() + 0.0
    }))
}

/// So the preset menu stays short.
pub const MAX_EQ_PRESETS: usize = 20;
/// In characters, so a name fits the preset button.
const MAX_EQ_PRESET_NAME: usize = 40;

/// Equaliser gains saved under a name of the user's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqPreset {
    pub name: String,
    pub gains: crate::audio::eq::Gains,
}

/// A preset's name as kept: trimmed, bounded, `None` if empty.
fn preset_name(name: &str) -> Option<String> {
    let name: String = name.trim().chars().take(MAX_EQ_PRESET_NAME).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Each preset read on its own, so one that won't loses only itself.
fn eq_presets<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<EqPreset>, D::Error> {
    Ok(each_read(Vec::deserialize(d)?)
        .filter_map(|preset: EqPreset| {
            Some(EqPreset {
                name: preset_name(&preset.name)?,
                ..preset
            })
        })
        .take(MAX_EQ_PRESETS)
        .collect())
}

/// Devices kept a correction, the oldest dropped past it.
const MAX_HEADPHONES: usize = 20;

/// AutoEq's correction for one output device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Headphones {
    /// The device's cpal ID.
    pub device: String,
    /// The AutoEq model shown.
    pub name: String,
    pub gains: crate::audio::eq::Gains,
    pub on: bool,
}

/// Far longer than a cpal ID.
const MAX_DEVICE_ID: usize = 512;

/// Each correction read on its own, keeping the newest for each device.
fn headphones<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Headphones>, D::Error> {
    let mut stored: Vec<serde_json::Value> = Vec::deserialize(d)?;
    stored.reverse();
    let mut kept: Vec<Headphones> = Vec::new();
    for fix in each_read::<Headphones>(stored) {
        if kept.len() == MAX_HEADPHONES {
            break;
        }
        if fix.name.len() <= crate::autoeq::MAX_NAME
            && fix.device.len() <= MAX_DEVICE_ID
            && !kept.iter().any(|k| k.device == fix.device)
        {
            kept.push(fix);
        }
    }
    kept.reverse();
    Ok(kept)
}

/// An output device by cpal's ID, with its name for while it is unplugged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 0.8,
            muted: false,
            normalise: crate::audio::Normalise::Normal,
            discord: true,
            autoplay: true,
            radio_max_minutes: 0,
            radio_songs_only: false,
            youtube_history: true,
            history_paused: false,
            play_counts_after: DEFAULT_PLAY_COUNT_SECS,
            rating_buttons: true,
            shuffle: false,
            smart_shuffle: false,
            repeat: 0,
            sidebar_collapsed: false,
            quality: Quality::High,
            metered_quality: None,
            premium_account: false,
            no_premium: false,
            crossfade: false,
            // Long enough to blend two songs, short enough to keep most of an ending.
            crossfade_secs: 6.0,
            automix: false,
            fade_on_skip: false,
            pause_on_unplug: true,
            speed: 1.0,
            audio_cache_mb: DEFAULT_AUDIO_CACHE_MB,
            close_to_tray: true,
            check_updates: true,
            equaliser: false,
            equaliser_gains: Default::default(),
            equaliser_presets: Vec::new(),
            headphones: Vec::new(),
            crossfeed: false,
            mono: false,
            balance: 0.0,
            reverb: crate::audio::Reverb::Off,
            look: Look::Black,
            accent: Accent::Lily,
            language: String::new(),
            albums_by_artist: false,
            animated_art: false,
            lyrics_translations: false,
            lyrics_romanisation: false,
            window: None,
            mini_position: None,
            local_folders: Vec::new(),
            own_flacs: false,
            output_device: None,
            account_photo: None,
            pinned: Pins::default(),
            blocked_artists: Blocked::default(),
            block_ai: false,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read(settings_path())
            .map(|json| Self::parse(&json))
            .unwrap_or_default()
    }

    fn parse(json: &[u8]) -> Self {
        match serde_json::from_slice(json) {
            Ok(serde_json::Value::Object(file)) => Self::read(file, &Fields::new()),
            _ => {
                log::warn!("settings.json could not be read; using the defaults");
                Self::default()
            }
        }
    }

    /// Each setting on its own, so one that won't read (a hand edit, a newer
    /// version's choice) falls back alone, to `base`'s value or the default,
    /// never taking an opt-out such as `youtube_history` with it.
    fn read(mut file: Fields, base: &Fields) -> Self {
        // Before 0.1.5 there was only a Premium audio switch, whose off is Normal.
        if !file.contains_key("quality") && file.get("premium_audio") == Some(&false.into()) {
            file.insert("quality".into(), "normal".into());
        }
        // Each field reads on its own, so a whole file that reads is what the loop would keep.
        let mut settings = Self::deserialize(&file).unwrap_or_else(|_| {
            let mut kept = serde_json::Map::new();
            for (key, value) in file {
                kept.insert(key.clone(), value);
                if Self::deserialize(&kept).is_err() {
                    log::warn!("setting {key} could not be read");
                    match base.get(&key) {
                        Some(value) => kept.insert(key, value.clone()),
                        None => kept.remove(&key),
                    };
                }
            }
            Self::deserialize(&kept).unwrap_or_default()
        });
        // The app divides by it, so it must agree with the player's.
        settings.speed = settings
            .speed
            .clamp(crate::audio::MIN_SPEED, crate::audio::MAX_SPEED);
        settings.balance = settings.balance.clamp(-1.0, 1.0);
        let max_db = crate::audio::eq::MAX_DB;
        let clamp = |gains: &mut crate::audio::eq::Gains| {
            *gains = gains.map(|db| db.clamp(-max_db, max_db));
        };
        clamp(&mut settings.equaliser_gains);
        settings
            .equaliser_presets
            .iter_mut()
            .for_each(|p| clamp(&mut p.gains));
        settings.crossfade_secs = settings
            .crossfade_secs
            .clamp(CROSSFADE_SECS[0], CROSSFADE_SECS[CROSSFADE_SECS.len() - 1]);
        settings
    }

    /// `backup` keeping this PC's own (folders, devices, window, account) and
    /// the player's state, so the song playing carries on.
    pub fn restoring(&self, mut backup: Settings) -> Settings {
        backup.volume = self.volume;
        backup.muted = self.muted;
        backup.shuffle = self.shuffle;
        backup.smart_shuffle = self.smart_shuffle;
        backup.repeat = self.repeat;
        backup.sidebar_collapsed = self.sidebar_collapsed;
        backup.premium_account = self.premium_account;
        backup.no_premium = self.no_premium;
        backup.window = self.window;
        backup.mini_position = self.mini_position;
        backup.local_folders.clone_from(&self.local_folders);
        backup.output_device.clone_from(&self.output_device);
        backup.headphones.clone_from(&self.headphones);
        backup.account_photo.clone_from(&self.account_photo);
        // The run's AI music list.
        backup
            .blocked_artists
            .set_listed(self.blocked_artists.listed());
        backup
    }

    /// A backup's settings over these, read as `load` does; any it lacks or
    /// that won't read stay.
    pub fn with_backup(&self, fields: Fields) -> Settings {
        let base = match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(file)) => file,
            _ => Fields::new(),
        };
        let mut file = base.clone();
        file.extend(fields);
        self.restoring(Self::read(file, &base))
    }

    /// A backup file, with what `restoring` keeps at its defaults.
    pub fn backup(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec_pretty(&Backup {
            app: BACKUP_APP.into(),
            version: BACKUP_VERSION,
            settings: Self::default().restoring(self.clone()),
        })
    }

    /// A backup file's settings, or why it isn't one.
    pub fn read_backup(path: &Path) -> Result<Fields, String> {
        let mut json = Vec::new();
        // A backup is a few KB, so never more than 1 MB is read.
        File::open(path)
            .and_then(|file| file.take(BACKUP_MAX + 1).read_to_end(&mut json))
            .map_err(|e| tr!("Couldn't read the file: {}", e))?;
        if json.len() as u64 > BACKUP_MAX {
            return Err(tr!("This file is too large to be a settings backup.").into());
        }
        Self::from_backup(&json).map_err(Into::into)
    }

    fn from_backup(json: &[u8]) -> Result<Fields, &'static str> {
        let backup = serde_json::from_slice::<Backup<Fields>>(json)
            .ok()
            .filter(|b| b.app == BACKUP_APP && b.version > 0)
            .ok_or(tr!("This file isn't a Lily settings backup."))?;
        if backup.version > BACKUP_VERSION {
            return Err(tr!("This backup is from a newer version of Lily."));
        }
        Ok(backup.settings)
    }

    pub fn set_quality(&mut self, quality: Quality) {
        self.quality = quality;
    }

    /// The quality to ask for now, asking `metered` only should it matter.
    pub fn quality_now(&self, metered: impl FnOnce() -> bool) -> Quality {
        match self.metered_quality {
            Some(quality) if metered() => quality,
            _ => self.quality,
        }
    }

    /// The bands played through `device`: the user's while on, plus the
    /// device's correction while that is on, left for the equaliser to clamp.
    pub fn equaliser(&self, device: Option<&str>) -> Option<crate::audio::eq::Gains> {
        let own = self.equaliser.then_some(self.equaliser_gains);
        let Some(fix) = self.headphones(device).filter(|h| h.on) else {
            return own;
        };
        Some(own.map_or(fix.gains, |own| {
            std::array::from_fn(|band| own[band] + fix.gains[band])
        }))
    }

    pub fn headphones(&self, device: Option<&str>) -> Option<&Headphones> {
        let device = device?;
        self.headphones.iter().find(|h| h.device == device)
    }

    /// Replaces the device's correction, as the newest.
    pub fn save_headphones(&mut self, headphones: Headphones) {
        self.headphones.retain(|h| h.device != headphones.device);
        self.headphones.push(headphones);
        let over = self.headphones.len().saturating_sub(MAX_HEADPHONES);
        self.headphones.drain(..over);
    }

    /// The built-in presets, then the user's own, as the menu lists them.
    pub fn eq_presets(&self) -> impl Iterator<Item = (&str, &crate::audio::eq::Gains)> {
        (crate::audio::eq::PRESETS
            .iter()
            .map(|(name, gains)| (*name, gains)))
        .chain((self.equaliser_presets.iter()).map(|p| (p.name.as_str(), &p.gains)))
    }

    /// Saves the bands as `name`, over any preset of that name in any case;
    /// false for an empty name or, for a new one, a full list.
    pub fn save_eq_preset(&mut self, name: &str) -> bool {
        let Some(name) = preset_name(name) else {
            return false;
        };
        let preset = EqPreset {
            gains: self.equaliser_gains,
            name,
        };
        let key = preset.name.to_lowercase();
        let presets = &mut self.equaliser_presets;
        match presets.iter().position(|p| p.name.to_lowercase() == key) {
            Some(i) => presets[i] = preset,
            None if presets.len() < MAX_EQ_PRESETS => presets.push(preset),
            None => return false,
        }
        true
    }

    /// How a track moves into the next, as set; the caller keeps an album in
    /// order gapless.
    pub fn transition(&self) -> crate::audio::Transition {
        use crate::audio::Transition;
        if self.automix {
            Transition::Automix
        } else if self.crossfade {
            Transition::Crossfade(f64::from(self.crossfade_secs))
        } else {
            Transition::Gapless
        }
    }

    pub fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        if !on {
            self.smart_shuffle = false;
        }
    }

    pub fn save(&self) {
        // Pretty, as people open this file to look at it.
        let result = std::fs::create_dir_all(data_dir()).and_then(|()| {
            let json = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
            write_atomic(&settings_path(), &json)
        });
        if let Err(e) = result {
            log::warn!("could not save settings: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_setting_resets_only_itself() {
        let settings = Settings::parse(
            br#"{"youtube_history": false, "accent": "Blue", "equaliser_gains": [1], "volume": 0.5}"#,
        );
        assert!(!settings.youtube_history, "the opt-out is kept");
        assert_eq!(settings.volume, 0.5);
        assert_eq!(settings.accent, Accent::Lily);
        assert_eq!(settings.equaliser_gains, [0.0; 10]);
        assert_eq!(Settings::parse(b"not json"), Settings::default());
    }

    #[test]
    fn six_old_equaliser_bands_carry_over_to_ten() {
        let old = Settings::parse(br#"{"equaliser_gains": [1, 2, 3, 4, 5, 6]}"#);
        let gains = old.equaliser_gains;
        // 31 Hz holds the old lowest, at 60 Hz; 62 Hz is just past it.
        // 250 Hz is about halfway, in octaves, from 150 to 400 Hz.
        assert_eq!(gains, [1.0, 1.0, 2.0, 3.0, 3.0, 4.0, 5.0, 5.0, 6.0, 6.0]);
        let bass = Settings::parse(br#"{"equaliser_gains": [6, 4, 1, 0, 0, 0]}"#);
        assert_eq!(bass.equaliser_gains, crate::audio::eq::PRESETS[1].1);
        let ten = Settings::parse(br#"{"equaliser_gains": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]}"#);
        assert_eq!(ten.equaliser_gains[9], 10.0);
    }

    #[test]
    fn saves_and_replaces_presets_by_name() {
        let mut settings = Settings::default();
        settings.equaliser_gains[0] = 6.0;
        assert!(settings.save_eq_preset(" Car "));
        assert!(
            !settings.save_eq_preset("  "),
            "an empty name saves nothing"
        );
        settings.equaliser_gains[0] = 3.0;
        assert!(settings.save_eq_preset("car"));
        assert_eq!(
            settings.equaliser_presets,
            [EqPreset {
                name: "car".into(),
                gains: settings.equaliser_gains
            }]
        );
        let (name, _) = settings.eq_presets().last().unwrap();
        assert_eq!(name, "car", "after the built-in ones");
        assert!(settings.save_eq_preset(&"x".repeat(99)));
        assert_eq!(settings.equaliser_presets[1].name.len(), MAX_EQ_PRESET_NAME);
    }

    #[test]
    fn refuses_a_new_preset_once_full() {
        let mut settings = Settings::default();
        assert!((0..MAX_EQ_PRESETS).all(|n| settings.save_eq_preset(&n.to_string())));
        assert!(!settings.save_eq_preset("One more"));
        assert!(
            settings.save_eq_preset("0"),
            "a full list still takes a replacement"
        );
        assert_eq!(settings.equaliser_presets.len(), MAX_EQ_PRESETS);
    }

    #[test]
    fn reads_only_whole_presets() {
        let settings = Settings::parse(
            br#"{"equaliser_presets": [{"name": " Car ", "gains": [99, 0, 0, 0, 0, 0, 0, 0, 0, 0]},
                {"name": " ", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0]},
                {"name": "Short", "gains": [1, 2]}, {"name": 4}], "volume": 0.5}"#,
        );
        assert_eq!(settings.equaliser_presets.len(), 1);
        assert_eq!(settings.equaliser_presets[0].name, "Car");
        assert_eq!(
            settings.equaliser_presets[0].gains[0],
            crate::audio::eq::MAX_DB
        );
        assert_eq!(settings.volume, 0.5);
        assert!(Settings::parse(b"{}").equaliser_presets.is_empty());
    }

    fn buds(device: &str) -> Headphones {
        Headphones {
            device: device.into(),
            name: "Buds".into(),
            gains: [6.0, 0.0, -4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 7.0, -12.0],
            on: true,
        }
    }

    #[test]
    fn adds_the_correction_on_its_device_alone() {
        let mut settings = Settings {
            equaliser_gains: [3.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 8.0, -2.0],
            ..Default::default()
        };
        settings.save_headphones(buds("buds"));
        assert_eq!(settings.equaliser(Some("speakers")), None, "as before");
        assert_eq!(settings.equaliser(None), None);
        assert_eq!(
            settings.equaliser(Some("buds")),
            Some(buds("buds").gains),
            "alone with the equaliser off"
        );
        settings.equaliser = true;
        assert_eq!(
            settings.equaliser(Some("buds")),
            Some([9.0, 0.0, -4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 15.0, -14.0]),
            "the equaliser clamps the sum"
        );
        settings.headphones[0].on = false;
        assert_eq!(
            settings.equaliser(Some("buds")),
            Some(settings.equaliser_gains)
        );
    }

    #[test]
    fn keeps_one_correction_per_device_and_the_newest() {
        let mut settings = Settings::default();
        for n in 0..=MAX_HEADPHONES {
            settings.save_headphones(buds(&n.to_string()));
        }
        settings.save_headphones(Headphones {
            name: "Again".into(),
            ..buds("5")
        });
        assert_eq!(settings.headphones.len(), MAX_HEADPHONES);
        assert!(settings.headphones(Some("0")).is_none(), "the oldest went");
        assert_eq!(settings.headphones.last().unwrap().name, "Again");
        let json = br#"{"headphones": [{"device": "a", "name": "A", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 1], "on": true},
            {"device": "c", "name": "Old", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "on": true},
            {"device": "b", "name": "B", "gains": [1, 2], "on": true}, {"device": 4},
            {"device": "c", "name": "New", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "on": true}]}"#;
        let read = Settings::parse(json).headphones;
        let names: Vec<&str> = read.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            ["A", "New"],
            "only whole ones, the newest per device"
        );
        let long = |device: &str, name: &str| {
            let json = format!(
                r#"{{"headphones": [{{"device": "{device}", "name": "{name}", "gains": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0], "on": true}}]}}"#
            );
            Settings::parse(json.as_bytes()).headphones.len()
        };
        assert_eq!(long("d", &"n".repeat(crate::autoeq::MAX_NAME)), 1);
        assert_eq!(long("d", &"n".repeat(crate::autoeq::MAX_NAME + 1)), 0);
        assert_eq!(long(&"d".repeat(MAX_DEVICE_ID + 1), "n"), 0);
        let many: Vec<String> = (0..=MAX_HEADPHONES)
            .map(|n| serde_json::to_string(&buds(&n.to_string())).unwrap())
            .collect();
        let json = format!(r#"{{"headphones": [{}]}}"#, many.join(","));
        let read = Settings::parse(json.as_bytes()).headphones;
        assert_eq!(read.len(), MAX_HEADPHONES);
        assert_eq!(read[0].device, "1", "the oldest went");
    }

    #[test]
    fn fills_missing_fields_with_defaults() {
        let settings: Settings = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(settings.volume, 0.5);
        assert_eq!(settings.normalise, crate::audio::Normalise::Normal);
        assert!(!settings.crossfade, "off until chosen");
        assert!(!settings.automix, "off until chosen");
        assert!(!settings.albums_by_artist, "YouTube's order until chosen");
        assert!(!settings.block_ai, "off until chosen");
        assert!(
            CROSSFADE_SECS.contains(&settings.crossfade_secs),
            "a length Settings offers"
        );
        assert!(settings.pause_on_unplug);
        assert!(!settings.own_flacs, "off until chosen");
        assert_eq!(settings.quality, Quality::High);
        assert_eq!(settings.audio_cache_mb, DEFAULT_AUDIO_CACHE_MB);
    }

    #[test]
    fn reads_only_an_audio_cache_size_settings_offers() {
        let mb = |json: &str| Settings::parse(json.as_bytes()).audio_cache_mb;
        assert_eq!(mb(r#"{"audio_cache_mb":40}"#), 40);
        assert_eq!(mb(r#"{"audio_cache_mb":250}"#), 250);
        assert_eq!(mb(r#"{"audio_cache_mb":300}"#), DEFAULT_AUDIO_CACHE_MB);
        assert_eq!(mb(r#"{"audio_cache_mb":"big"}"#), DEFAULT_AUDIO_CACHE_MB);
        assert!(AUDIO_CACHE_MB.contains(&DEFAULT_AUDIO_CACHE_MB));
        assert_eq!(mb_bytes(Settings::default().audio_cache_mb), 500_000_000);
    }

    #[test]
    fn reads_only_a_radio_length_settings_offers() {
        let minutes = |json: &str| Settings::parse(json.as_bytes()).radio_max_minutes;
        assert_eq!(minutes("{}"), 0, "no limit until chosen");
        assert_eq!(minutes(r#"{"radio_max_minutes":8}"#), 8);
        assert_eq!(minutes(r#"{"radio_max_minutes":7}"#), 0);
        assert!(!Settings::parse(b"{}").radio_songs_only);
    }

    #[test]
    fn reads_only_a_play_delay_settings_offers() {
        let after = |json: &str| Settings::parse(json.as_bytes()).play_counts_after;
        assert_eq!(after("{}"), 30, "as before the setting");
        assert_eq!(after(r#"{"play_counts_after":60}"#), 60);
        assert_eq!(after(r#"{"play_counts_after":45}"#), 30);
        assert!(!Settings::parse(b"{}").history_paused);
        assert!(Settings::parse(br#"{"history_paused":true}"#).history_paused);
    }

    #[test]
    fn reads_normalise_from_older_versions() {
        use crate::audio::Normalise;
        let level = |json: &str| Settings::parse(json.as_bytes()).normalise;
        assert_eq!(level(r#"{"normalise":false}"#), Normalise::Off);
        assert_eq!(level(r#"{"normalise":true}"#), Normalise::Normal);
        let quiet = Settings {
            normalise: Normalise::Quiet,
            ..Default::default()
        };
        let json = serde_json::to_string(&quiet).unwrap();
        assert_eq!(level(&json), Normalise::Quiet, "and its own");
    }

    #[test]
    fn reads_quality_from_older_versions() {
        let quality = |json: &str| Settings::parse(json.as_bytes()).quality;
        assert_eq!(quality(r#"{"premium_audio":false}"#), Quality::Normal);
        assert_eq!(quality(r#"{"premium_audio":true}"#), Quality::High);
        assert_eq!(
            quality(r#"{"premium_audio":false,"quality":"high"}"#),
            Quality::High,
            "a later version's own choice"
        );
        assert_eq!(
            Quality::from_index(Quality::Normal.index()),
            Quality::Normal
        );
        assert_eq!(Quality::High.max_kbps(), None);
    }

    #[test]
    fn a_metered_quality_applies_only_while_metered() {
        let mut settings = Settings::parse(br#"{"quality":"normal"}"#);
        assert_eq!(settings.metered_quality, None, "the same until chosen");
        let now = settings.quality_now(|| panic!("asked though unset"));
        assert_eq!(now, Quality::Normal);
        settings.metered_quality = Some(Quality::Low);
        assert_eq!(settings.quality_now(|| true), Quality::Low);
        assert_eq!(settings.quality_now(|| false), Quality::Normal);
        let json = serde_json::to_string(&settings).unwrap();
        let back = Settings::parse(json.as_bytes()).metered_quality;
        assert_eq!(back, Some(Quality::Low));
    }

    #[test]
    fn looks_and_accents_round_trip_their_index() {
        for (i, accent) in Accent::ALL.into_iter().enumerate() {
            assert_eq!(accent.index(), i as i32, "ALL is in declaration order");
            assert_eq!(Accent::from_index(accent.index()), accent);
        }
        assert_eq!(Accent::from_index(-1), Accent::Lily);
        assert_eq!(Accent::from_index(99), Accent::Lily);
        assert_eq!(Accent::Artwork.rgb(), None);
        for look in [Look::Dark, Look::Light, Look::Black, Look::System] {
            assert_eq!(Look::from_index(look.index()), look);
        }
        let settings: Settings =
            serde_json::from_str(r#"{"look":"black","accent":"artwork"}"#).unwrap();
        assert_eq!(
            (settings.look, settings.accent),
            (Look::Black, Accent::Artwork)
        );
    }

    #[test]
    fn looks_load_as_before_and_system_round_trips() {
        let look = |json: &str| Settings::parse(json.as_bytes()).look;
        assert_eq!(look("{}"), Look::Black);
        assert_eq!(look(r#"{"look":"dark"}"#), Look::Dark);
        assert_eq!(look(r#"{"look":"light"}"#), Look::Light);
        let system = Settings {
            look: Look::System,
            ..Default::default()
        };
        let json = serde_json::to_string(&system).unwrap();
        assert!(json.contains(r#""look":"system""#));
        assert_eq!(look(&json), Look::System);
    }

    fn round_trip(settings: &Settings) -> Settings {
        Settings::default().with_backup(Settings::from_backup(&settings.backup().unwrap()).unwrap())
    }

    #[test]
    fn a_backup_carries_the_preferences() {
        let mut settings = Settings {
            look: Look::Light,
            speed: 1.25,
            balance: 0.5,
            radio_max_minutes: 8,
            radio_songs_only: true,
            youtube_history: false,
            blocked_artists: [crate::api::ArtistRef {
                id: Some("UC1".into()),
                name: "Currents".into(),
            }]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        settings.equaliser_gains[0] = 6.0;
        let preferences = settings.clone();
        settings.volume = 0.3;
        settings.muted = true;
        settings.repeat = 2;
        assert_eq!(
            round_trip(&settings),
            preferences,
            "the player's state stays"
        );
    }

    #[test]
    fn a_backup_leaves_this_pcs_own_out() {
        let here = Settings {
            account_photo: Some("https://photo.example/me".into()),
            local_folders: vec![PathBuf::from(r"C:\Music\Mine")],
            output_device: Some(OutputDevice {
                id: "device-id".into(),
                name: "Speakers".into(),
            }),
            headphones: vec![buds("buds-id")],
            premium_account: true,
            volume: 0.3,
            ..Default::default()
        };
        let json = String::from_utf8(here.backup().unwrap()).unwrap();
        for own in ["photo.example", "Mine", "device-id", "buds-id"] {
            assert!(!json.contains(own), "{own} is left out");
        }
        assert_eq!(round_trip(&here), Settings::default());

        let mut held = here.clone();
        held.blocked_artists
            .set_listed(Some(["Listed"].into_iter().collect()));
        let restored = held.restoring(Settings {
            look: Look::Dark,
            volume: 1.0,
            ..Default::default()
        });
        assert_eq!(restored.look, Look::Dark);
        assert_eq!(restored.volume, 0.3);
        assert_eq!(restored.local_folders, here.local_folders);
        assert_eq!(restored.headphones, here.headphones);
        assert_eq!(restored.account_photo, here.account_photo);
        assert!(restored.premium_account);
        assert!(
            restored.blocked_artists.is_listed(),
            "the run's AI list stays"
        );
    }

    #[test]
    fn restores_only_a_lily_backup() {
        let whole = Settings::default().backup().unwrap();
        assert!(Settings::from_backup(&whole[..whole.len() / 2]).is_err());
        for json in [
            r#"{"look": "dark"}"#,
            r#"{"app": "Other", "version": 1, "settings": {}}"#,
            r#"{"app": "Lily", "version": 1}"#,
            r#"{"app": "Lily", "version": 1, "settings": [1]}"#,
            r#"{"app": "Lily", "version": 2, "settings": {}}"#,
            r#"{"app": "Lily", "version": 0, "settings": {}}"#,
            "[]",
        ] {
            assert!(Settings::from_backup(json.as_bytes()).is_err(), "{json}");
        }
        let lone = br#"{"app": "Lily", "version": 1, "settings": {"speed": 99, "accent": 3, "equaliser_gains": [99, 0, 0, 0, 0, 0, 0, 0, 0, 0]}}"#;
        let here = Settings {
            radio_songs_only: true,
            accent: Accent::Blue,
            ..Default::default()
        };
        let settings = here.with_backup(Settings::from_backup(lone).unwrap());
        assert!(settings.radio_songs_only, "one the backup lacks stays");
        assert_eq!(
            settings.speed,
            crate::audio::MAX_SPEED,
            "clamped as on load"
        );
        assert_eq!(settings.equaliser_gains[0], crate::audio::eq::MAX_DB);
        assert_eq!(
            settings.accent,
            Accent::Blue,
            "a value that won't read stays as it was"
        );
    }

    #[test]
    fn system_shows_light_or_black_and_others_never_ask() {
        assert_eq!(Look::System.resolve(|| true), Look::Light);
        assert_eq!(Look::System.resolve(|| false), Look::Black);
        for look in [Look::Dark, Look::Light, Look::Black] {
            assert_eq!(look.resolve(|| unreachable!()), look);
        }
    }
}
