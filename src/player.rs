//! Local Spotify Connect playback through librespot.
//!
//! The engine owns one librespot session, player, mixer, and Spirc (the
//! Connect state machine). Player events are folded into a [`LocalState`]
//! snapshot that is pushed to the interface whenever something changed;
//! commands from the interface go straight to Spirc, which keeps Spotify's
//! cluster state in sync so phones and other clients see what this device
//! is doing.

mod queue_rows;
pub use queue_rows::LocalQueueRows;
use queue_rows::QueueView;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use librespot_connect::{
    ConnectConfig, LoadContextOptions, LoadRequest, LoadRequestOptions, Options, PlayingTrack,
    Spirc,
};
use librespot_core::{
    FileId, SpotifyUri,
    authentication::Credentials,
    cache::Cache,
    config::{DeviceType, SessionConfig},
    dealer::{manager::BoxedStreamResult, protocol::Message},
    error::ErrorKind,
    session::Session,
    spotify_id::SpotifyId,
};
use librespot_metadata::{
    Album as MetadataAlbum, Metadata, Track as MetadataTrack,
    album::AlbumType,
    audio::{AudioItem, UniqueFields},
};
use librespot_playback::{
    audio_backend::Sink,
    config::{Bitrate, NormalisationType, PlayerConfig, VolumeCtrl},
    mixer::{self, Mixer, MixerConfig, NoOpVolume, VolumeGetter},
    player::{Player, PlayerEvent},
};
use librespot_protocol::{
    connect::{Cluster, ClusterUpdate},
    player::PlayerState,
};
use sha1::{Digest, Sha1};

use crate::api::models::ArtistRef;
use crate::sink::{AudioControl, DeviceHook, ErrorHook, RodioSink};
use crate::vis::{AudioTap, Tapped};

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub device_name: String,
    pub bitrate_kbps: u16,
    pub normalisation: bool,
    pub autoplay: bool,
    pub gapless: bool,
    /// The saved output, an id or an older build's name (`crate::sink::Saved`).
    pub audio_device: Option<String>,
    pub initial_volume: u16,
    pub volume_dir: PathBuf,
    pub audio_cache_dir: Option<PathBuf>,
    pub audio_cache_limit: Option<u64>,
    /// Output buffer length in milliseconds.
    pub buffer_ms: u32,
    pub tap: Arc<AudioTap>,
    /// The equalizer's settings, shared with the window that sets them.
    pub eq: crate::eq::SharedEq,
    /// Proxy used by the Web API client. Librespot only uses the HTTP form.
    pub proxy: crate::settings::ProxyConfig,
    /// The folder a playlist's `spotify:local:` songs play from.
    pub local_files: Option<PathBuf>,
}

impl EngineConfig {
    /// A stable Connect device id derived from the name, so Spotify keeps
    /// recognising this computer across restarts.
    pub fn device_id(&self) -> String {
        hex(&Sha1::digest(self.device_name.as_bytes()))
    }

    pub fn open_cache(&self) -> Result<Cache> {
        Cache::new(
            None,
            Some(self.volume_dir.as_path()),
            self.audio_cache_dir.as_deref(),
            self.audio_cache_limit,
        )
        .map(Cache::with_memory_credentials)
        .context("unable to open the playback cache")
    }

    fn bitrate(&self) -> Bitrate {
        match self.bitrate_kbps {
            96 => Bitrate::Bitrate96,
            160 => Bitrate::Bitrate160,
            _ => Bitrate::Bitrate320,
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Playback {
    #[default]
    Stopped,
    Loading,
    Playing,
    Paused,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepeatMode {
    #[default]
    Off,
    Context,
    Track,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Context,
            Self::Context => Self::Track,
            Self::Track => Self::Off,
        }
    }

    pub fn api_name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Context => "context",
            Self::Track => "track",
        }
    }

    pub fn from_api(name: &str) -> Self {
        match name {
            "context" => Self::Context,
            "track" => Self::Track,
            _ => Self::Off,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalTrack {
    pub uri: String,
    pub title: String,
    pub artists: Vec<ArtistRef>,
    pub album: String,
    pub art_url: Option<String>,
    pub art_small_url: Option<String>,
    pub duration_ms: u32,
    pub is_episode: bool,
}

impl LocalTrack {
    pub fn artist_names(&self) -> String {
        crate::api::models::join_names(self.artists.iter().map(|artist| artist.name.as_str()))
    }
}

/// The engine error for a song whose decryption key Spotify refused. The app
/// answers it with a banner explaining what still works, rather than the
/// text itself.
pub const AUDIO_KEY_REFUSED: &str = "Spotify refused the audio key. Try again later";

/// A decoder load can be replaced before it produces a TrackChanged event.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeLoad {
    pub id: u64,
    /// Cached tracks can start directly, without a Loading event.
    pub loading_uri: Option<Arc<str>>,
}

/// How Connect handles the item failure on this snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadFailureEffect {
    #[default]
    Stop,
    SkipUnavailable,
    PreloadUnavailable,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalState {
    pub native_load: Option<NativeLoad>,
    /// URIs marked unavailable in this Connect session, including speculative preloads.
    pub unavailable_tracks: Arc<HashSet<String>>,
    /// This occurrence advanced from an unavailable item into a native manual queue row.
    pub queued_after_unavailable: bool,
    pub queue_rows: LocalQueueRows,
    /// Local occurrence bound to this native selection, when known.
    pub played_manual_row: Option<u64>,
    pub playback: Playback,
    pub track: Option<LocalTrack>,
    /// The Connect track playing as a recommendation after a collection.
    /// The audio player and Connect state can report a track in either order.
    pub autoplay_track: Option<String>,
    pub position_ms: u32,
    /// Offset from Loading for the incoming occurrence, until its metadata arrives.
    pub pending_load_position_ms: Option<u32>,
    /// When `position_ms` was observed; `None` while not advancing.
    pub position_at: Option<Instant>,
    pub volume: u16,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    /// The librespot engine's Spotify session is alive. Connect device
    /// activity is separate: Spotify may make this device inactive while the
    /// session remains ready to be activated by the next load.
    pub connected: bool,
    pub username: String,
    pub active_client: String,
    pub error: Option<String>,
    /// Present only on the snapshot reporting a failed track load.
    pub failed_load_uri: Option<String>,
    /// Copies of this failed URI removed from the native manual queue by this event.
    pub removed_manual_copies: usize,
    /// Local occurrences corresponding to the copies in this one failure.
    pub removed_manual_rows: Vec<u64>,
    /// Applies only to the event that supplied `failed_load_uri`.
    pub failure_effect: LoadFailureEffect,
    /// Latest Spotifast start enqueued on Spirc. Spirc does not return its native load ID.
    pub submitted_start: Option<u64>,
    /// First URI when the local dispatch specifies its starting row.
    pub submitted_first_track: Option<Arc<str>>,
    /// Latest submission observed when reading the failed request's ID-change event.
    /// An earlier watermark rules out a newer command. The reader can lag the producer.
    pub failure_watermark: Option<u64>,
    /// Watermark observed while reading the native request-ID change for this occurrence.
    pub occurrence_watermark: Option<u64>,
    pub seek_sequence: u64,
    /// The engine is fetching a track right now, even when the previous
    /// track's `playback` still reads `Playing` so its controls stay visible
    /// through the swap.
    pub loading: bool,
    /// A newly loaded track, including another play of the same URI.
    pub track_sequence: u64,
    /// Another play of the same track started, and its start position has
    /// not arrived yet. The track looks unchanged, so the `Playing` or
    /// `Paused` that brings the position counts as a seek for media
    /// controls, which would otherwise count on past the end (#587).
    pub replay_pending: bool,
}

/// What local playback was doing when its session ended, so the engine
/// can pick it up again after reconnecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Interrupted {
    pub uri: String,
    pub position_ms: u32,
    /// Playing or loading, as opposed to paused.
    pub playing: bool,
}

impl LocalState {
    /// The track and position to come back to, if something was on.
    pub fn interrupted(&self) -> Option<Interrupted> {
        let track = self.track.as_ref()?;
        if self.playback == Playback::Stopped {
            return None;
        }
        Some(Interrupted {
            uri: track.uri.clone(),
            position_ms: self.position_now(),
            playing: matches!(self.playback, Playback::Playing | Playback::Loading),
        })
    }

    /// The position now, interpolated from the last report while playing.
    pub fn position_now(&self) -> u32 {
        match (self.playback, self.position_at) {
            (Playback::Playing, Some(at)) => {
                let elapsed = at.elapsed().as_millis() as u32;
                let limit = self
                    .track
                    .as_ref()
                    .map_or(u32::MAX, |track| track.duration_ms.max(self.position_ms));
                self.position_ms.saturating_add(elapsed).min(limit)
            }
            _ => self.position_ms,
        }
    }

    pub fn is_active(&self) -> bool {
        self.track.is_some() && self.playback != Playback::Stopped
    }

    pub fn is_autoplaying(&self) -> bool {
        self.is_active()
            && self
                .track
                .as_ref()
                .is_some_and(|track| self.autoplay_track.as_deref() == Some(track.uri.as_str()))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadSpec {
    pub context_uri: Option<String>,
    pub uris: Vec<String>,
    pub offset_uri: Option<String>,
    pub offset_index: Option<u32>,
    pub position_ms: u32,
    pub play: bool,
    pub shuffle: Option<bool>,
    /// Explicit repeat preference for a new load. Otherwise retain the
    /// engine's current preference instead of librespot's default (off).
    pub repeat: Option<RepeatMode>,
    /// Play what Spotify would follow `context_uri` with, its autoplay
    /// station, rather than the context itself.
    pub autoplay: bool,
}

/// A dropped Connect session retains its complete playback state. Live
/// replacement for an audio-settings change still uses a track pickup.
#[derive(Clone, Debug)]
pub enum PlaybackResume {
    Session(Arc<librespot_connect::PlaybackSnapshot>),
    Track(LoadSpec),
}

/// Session availability travels with the Connect snapshot it describes.
#[derive(Clone, Debug)]
pub(crate) struct RecoveryPoint {
    playback: PlaybackResume,
    unavailable_tracks: Arc<HashSet<String>>,
}

impl From<PlaybackResume> for RecoveryPoint {
    fn from(playback: PlaybackResume) -> Self {
        Self {
            playback,
            unavailable_tracks: Arc::default(),
        }
    }
}

impl LoadSpec {
    fn context_options(&self, current_repeat: RepeatMode) -> LoadContextOptions {
        if self.autoplay {
            LoadContextOptions::Autoplay
        } else {
            let repeat = self.repeat.unwrap_or(current_repeat);
            LoadContextOptions::Options(Options {
                shuffle: self.shuffle.unwrap_or(false),
                repeat: repeat == RepeatMode::Context,
                repeat_track: repeat == RepeatMode::Track,
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlayerCommand {
    Toggle,
    Next,
    Previous,
    /// Remove manually queued tracks and keep context tracks.
    ClearQueue,
    /// Queue a track, episode or local file after the ones already queued.
    AddToQueue(String),
    Seek(u32),
    /// The volume to keep: applied at once and told to Spotify Connect.
    Volume(u16),
    /// The slider mid-drag: applied at once, nothing sent. Every Connect
    /// update costs a round trip to Spotify, and librespot makes them one
    /// after another, so dragging through fifty values lagged by seconds.
    VolumePreview(u16),
    Shuffle(bool),
    Repeat(RepeatMode),
    Load(LoadSpec),
    /// Take over the active Connect session, including its queue and position.
    Transfer,
}

#[allow(clippy::large_enum_variant)]
pub enum EngineEvent {
    State(LocalState),
    SessionEnded,
    /// The output opened on the device an older build saved by `name`;
    /// the setting holds its `id` from now on.
    AudioDevice {
        name: String,
        id: String,
    },
    /// Spotify pushed a change to playback on another device: a switch,
    /// play or pause, another song or collection, shuffle or repeat.
    RemoteChanged,
    /// Spotify pushed a new volume for the device playing elsewhere, and
    /// nothing else changed. It carries the value, so no poll is needed.
    RemoteVolume {
        device_id: String,
        volume: u16,
    },
}

/// The parts of a Connect cluster push that the interface shows for
/// another device. Spotify pushes the whole cluster on every change
/// anywhere, including position heartbeats and this device's own updates,
/// so only a difference here is worth asking the Web API about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClusterView {
    active_device: String,
    context: String,
    track: String,
    playing: bool,
    shuffle: bool,
    repeat_context: bool,
    repeat_track: bool,
    volume: Option<u32>,
}

impl ClusterView {
    fn of(cluster: &Cluster) -> Self {
        let state = &cluster.player_state;
        Self {
            active_device: cluster.active_device_id.clone(),
            context: state.context_uri.clone(),
            track: state.track.uri.clone(),
            playing: state.is_playing && !state.is_paused,
            shuffle: state.options.shuffling_context,
            repeat_context: state.options.repeating_context,
            repeat_track: state.options.repeating_track,
            volume: cluster
                .device
                .get(&cluster.active_device_id)
                .map(|device| device.volume),
        }
    }

    /// Whether going from `self` to `next` changed what the interface shows
    /// for another device. While this device plays before and after, the
    /// engine's own events already carry every change.
    fn changed_elsewhere(&self, next: &Self, own_device: &str) -> bool {
        let ours = self.active_device == own_device && next.active_device == own_device;
        self != next && !ours
    }

    /// The new volume, when it is all that changed on the same device.
    fn volume_only(&self, next: &Self) -> Option<u16> {
        let volume = next.volume?;
        let same_otherwise = Self {
            volume: next.volume,
            ..self.clone()
        } == *next;
        same_otherwise.then(|| volume.min(u32::from(u16::MAX)) as u16)
    }
}

/// Forwards cluster pushes that change another device's playback, so the
/// interface shows them at once instead of on its next poll: a new volume
/// as it is, anything else as a reason to poll. Spotify pushes no cluster
/// back for this device's own announcement, so the first push often is the
/// next change on another device, and it counts as one: at most one extra
/// poll per connect.
async fn watch_cluster(
    mut updates: BoxedStreamResult<ClusterUpdate>,
    own_device: String,
    notify: Notify,
) {
    use futures_util::StreamExt as _;
    let mut shown = ClusterView::default();
    while let Some(update) = updates.next().await {
        let Some(cluster) = update.ok().and_then(|update| update.cluster.into_option()) else {
            continue;
        };
        let view = ClusterView::of(&cluster);
        if shown.changed_elsewhere(&view, &own_device) {
            notify(match shown.volume_only(&view) {
                Some(volume) => EngineEvent::RemoteVolume {
                    device_id: view.active_device.clone(),
                    volume,
                },
                None => EngineEvent::RemoteChanged,
            });
        }
        shown = view;
    }
}

pub type Notify = Arc<dyn Fn(EngineEvent) + Send + Sync>;

/// The parts of an engine that outlive its session (#268). librespot's
/// player keeps playing what it has already fetched when the session drops;
/// handed to the next engine, the song carries on through the reconnect
/// instead of stopping until the new session has loaded it again.
#[derive(Clone)]
pub struct KeptPlayer {
    player: Arc<Player>,
    mixer: Arc<dyn Mixer>,
    state: Arc<Mutex<LocalState>>,
    audio: Arc<AudioControl>,
}

impl KeptPlayer {
    /// Stops the song, when nothing is going to pick it up.
    pub fn stop(&self) {
        self.player.stop();
    }

    /// Pauses the song or plays it again, while there is no session to ask.
    /// False when it has no song left to pause or play.
    pub fn toggle(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.track.is_none() {
            return false;
        }
        // Shown at once, and a second toggle before the player answers
        // undoes the first instead of repeating it.
        match state.playback {
            Playback::Playing => {
                state.position_ms = state.position_now();
                state.position_at = None;
                state.playback = Playback::Paused;
                self.player.pause();
            }
            Playback::Paused => {
                state.position_at = Some(Instant::now());
                state.playback = Playback::Playing;
                self.player.play();
            }
            Playback::Stopped | Playback::Loading => return false,
        }
        true
    }

    /// Whether the player still has a song, playing or paused.
    pub fn has_song(&self) -> bool {
        self.now().is_some()
    }

    /// Where the song is now and whether it plays, or `None` once the
    /// player has nothing left.
    fn now(&self) -> Option<Interrupted> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .interrupted()
    }
}

pub struct Engine {
    player: Arc<Player>,
    spirc: Arc<Spirc>,
    session: Session,
    mixer: Arc<dyn Mixer>,
    device_id: String,
    state: Arc<Mutex<LocalState>>,
    /// What was playing when the session ended on its own.
    interrupted: Arc<Mutex<Option<Interrupted>>>,
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
    /// The session is being ended while its player plays on.
    closing: Arc<std::sync::atomic::AtomicBool>,
    audio: Arc<AudioControl>,
    /// The player came from a dropped session and still plays what that
    /// session left it, until something is loaded through this one.
    carrying: std::sync::atomic::AtomicBool,
}

impl Engine {
    pub(crate) fn credentials(&self) -> Option<Credentials> {
        self.session.cache().and_then(|cache| cache.credentials())
    }
    /// Connects to Spotify and announces this device on Spotify Connect.
    /// A player `kept` from an engine whose session dropped plays on, and
    /// this engine takes it over, instead of starting a player of its own.
    pub async fn connect(
        config: &EngineConfig,
        proxy: Option<reqwest::Url>,
        credentials: Credentials,
        cache: Cache,
        notify: Notify,
        kept: Option<KeptPlayer>,
    ) -> Result<Self> {
        let session_config = SessionConfig {
            device_id: config.device_id(),
            autoplay: Some(config.autoplay),
            proxy,
            ..SessionConfig::default()
        };
        let session = Session::new(session_config, Some(cache));
        let carrying = kept.is_some();
        let (player, mixer, state, audio) = match kept {
            Some(kept) => (kept.player, kept.mixer, kept.state, kept.audio),
            None => Self::start_player(config, &session, &notify)?,
        };

        let connect_config = ConnectConfig {
            name: config.device_name.clone(),
            device_type: DeviceType::Computer,
            initial_volume: config.initial_volume,
            disable_volume: false,
            volume_steps: 64,
            emit_set_queue_events: true,
            ..ConnectConfig::default()
        };
        let (spirc, spirc_task) = Spirc::new(
            connect_config,
            session.clone(),
            credentials,
            Arc::clone(&player),
            Arc::clone(&mixer),
        )
        .await
        .context("unable to connect to Spotify")?;
        if carrying {
            // Before Spirc's task runs, so everything it loads comes through
            // the new session. The song already playing keeps fetching the
            // rest of its file as it did.
            player.set_session(session.clone());
        }

        // Subscribed before the Spirc task starts the dealer, while its
        // builder still takes subscriptions. Without it the interface still
        // polls; it only learns of other devices' changes later.
        match session
            .dealer()
            .listen_for("hm://connect-state/v1/cluster", Message::from_raw)
        {
            Ok(updates) => {
                tokio::spawn(watch_cluster(
                    updates,
                    config.device_id(),
                    Arc::clone(&notify),
                ));
            }
            Err(error) => log::warn!("cluster updates unavailable: {error}"),
        }

        let closing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::spawn(watch_autoplay(
            spirc.watch_player_state(),
            Arc::clone(&state),
            Arc::clone(&notify),
            Arc::clone(&closing),
        ));

        {
            let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
            current.unavailable_tracks = Arc::default();
            current.queued_after_unavailable = false;
            current.played_manual_row = None;
            current.connected = true;
            current.username = session.username();
            notify(EngineEvent::State(current.clone()));
        }

        let shutting_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let interrupted: Arc<Mutex<Option<Interrupted>>> = Arc::default();
        let ended_flag = Arc::clone(&shutting_down);
        let ended_closing = Arc::clone(&closing);
        let ended_notify = Arc::clone(&notify);
        let ended_state = Arc::clone(&state);
        let ended_interrupted = Arc::clone(&interrupted);
        tokio::spawn(async move {
            spirc_task.await;
            let shut_down = ended_flag.load(std::sync::atomic::Ordering::SeqCst);
            if ended_closing.swap(true, std::sync::atomic::Ordering::SeqCst) {
                // The player and its state went on to another engine, which
                // owns them now: this session's end is no news to them.
                return;
            }
            {
                let mut current = ended_state.lock().unwrap_or_else(|p| p.into_inner());
                // Kept before the state is marked stopped, so a reconnect
                // knows what to pick up.
                *ended_interrupted.lock().unwrap_or_else(|p| p.into_inner()) =
                    current.interrupted();
                session_ended(&mut current, shut_down);
                ended_notify(EngineEvent::State(current.clone()));
            }
            if !shut_down {
                ended_notify(EngineEvent::SessionEnded);
            }
        });

        let device_id = config.device_id();
        Ok(Self {
            player,
            spirc: Arc::new(spirc),
            session,
            mixer,
            device_id,
            state,
            interrupted,
            shutting_down,
            closing,
            audio,
            carrying: std::sync::atomic::AtomicBool::new(carrying),
        })
    }

    /// A new player, with the mixer, output and state it plays through.
    #[allow(clippy::type_complexity)]
    fn start_player(
        config: &EngineConfig,
        session: &Session,
        notify: &Notify,
    ) -> Result<(
        Arc<Player>,
        Arc<dyn Mixer>,
        Arc<Mutex<LocalState>>,
        Arc<AudioControl>,
    )> {
        let normalisation_factor = Arc::new(std::sync::atomic::AtomicU64::new(1.0f64.to_bits()));
        let player_config = PlayerConfig {
            bitrate: config.bitrate(),
            gapless: config.gapless,
            normalisation: config.normalisation,
            normalisation_type: NormalisationType::Auto,
            position_update_interval: Some(Duration::from_secs(1)),
            // The fork reports each track's normalisation factor here, so
            // the tap can undo it for the visualisers: they show the music,
            // not the loudness housekeeping.
            normalisation_report: Some(Arc::clone(&normalisation_factor)),
            // librespot reads this folder's tags on its own player thread
            // when the engine starts, never on the UI thread.
            local_file_directories: config.local_files.iter().cloned().collect(),
            ..PlayerConfig::default()
        };

        let mixer_builder =
            mixer::find(Some("softvol")).ok_or_else(|| anyhow!("soft volume mixer missing"))?;
        // librespot's default curve spans 60 dB logarithmically, which puts
        // half the slider below -30 dB and every level anyone wants in its
        // top quarter. The cubic curve reaches -16 dB at the middle and -7 dB
        // at three quarters, spreading the useful range across the slider.
        let mixer = mixer_builder(MixerConfig {
            volume_ctrl: VolumeCtrl::Cubic(VolumeCtrl::DEFAULT_DB_RANGE),
            ..MixerConfig::default()
        })
        .context("unable to create the mixer")?;

        let state = Arc::new(Mutex::new(LocalState {
            volume: config.initial_volume,
            ..LocalState::default()
        }));
        let audio = AudioControl::new(config.buffer_ms);
        let (sink_builder, volume) = sink_builder(
            config,
            Arc::clone(&state),
            Arc::clone(notify),
            &mixer,
            Arc::clone(&normalisation_factor),
            Arc::clone(&audio),
        );
        let player = Player::new(player_config, session.clone(), volume, sink_builder);
        let events = player.get_player_event_channel();
        tokio::spawn(run_events(
            events,
            Arc::clone(&state),
            Arc::clone(notify),
            Arc::clone(&audio),
        ));
        Ok((player, mixer, state, audio))
    }

    /// The player and what it plays through, for the engine that replaces
    /// this one after its session dropped. Nothing stops it: the song plays
    /// on until the next engine takes it over or [`KeptPlayer::stop`].
    pub fn keep_player(&self) -> KeptPlayer {
        KeptPlayer {
            player: Arc::clone(&self.player),
            mixer: Arc::clone(&self.mixer),
            state: Arc::clone(&self.state),
            audio: Arc::clone(&self.audio),
        }
    }

    /// Whether the player still plays only what a dropped session left it:
    /// nothing has been loaded or picked up through this engine yet.
    pub fn carrying(&self) -> bool {
        self.carrying.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn stop_carrying(&self) {
        self.carrying
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Playback state to resume after replacing this engine.
    pub fn interrupted(&self) -> Option<Interrupted> {
        let ended = self
            .interrupted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        ended.or_else(|| {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .interrupted()
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// What this engine is heard at, kept past the engine itself: the next
    /// engine starts there.
    pub(crate) fn heard(&self) -> Heard {
        Heard {
            state: Arc::clone(&self.state),
        }
    }

    /// Applies a level set here to the mixer and the state at once, so the
    /// engine is heard at it from now on. Connect is told on release, not
    /// while the slider is still moving.
    fn note_volume(&self, volume: u16, preview: bool) -> Result<()> {
        self.mixer.set_volume(volume);
        self.state.lock().unwrap_or_else(|p| p.into_inner()).volume = volume;
        if !preview {
            self.spirc.set_volume(volume)?;
        }
        Ok(())
    }

    /// Whether Spotify classifies this album as an EP in its internal metadata.
    pub(crate) async fn album_is_ep(&self, album_uri: &str) -> Result<bool> {
        let uri = SpotifyUri::from_uri(album_uri).context("invalid album URI")?;
        let album = MetadataAlbum::get(&self.session, &uri)
            .await
            .context("album metadata")?;
        Ok(album.album_type == AlbumType::EP)
    }

    /// Spotify's own transcription of a track, as the raw JSON its clients
    /// read; `Ok(None)` when Spotify has none, an error when asking failed.
    pub async fn lyrics_json(&self, track_uri: &str) -> Result<Option<serde_json::Value>> {
        let Some(id) = track_uri
            .rsplit(':')
            .next()
            .and_then(|id| SpotifyId::from_base62(id).ok())
        else {
            return Ok(None);
        };
        let cover = self.album_cover(&id).await;
        let endpoint = lyrics_endpoint(&id, cover.as_ref());
        let answer = self
            .session
            .spclient()
            .request_as_json(&reqwest::Method::GET, &endpoint, None, None)
            .await;
        match answer {
            Ok(bytes) => {
                let (json, outcome) = read_lyrics(&bytes);
                log::info!("spotify lyrics {track_uri}: {outcome}");
                Ok(json)
            }
            // A redirect lands here too: librespot files it under not found,
            // and only the status in the error tells them apart.
            Err(error) if error.kind == ErrorKind::NotFound => {
                log::info!("spotify lyrics {track_uri}: not found ({error})");
                Ok(None)
            }
            Err(error) => {
                log::info!("spotify lyrics {track_uri}: failed ({error})");
                Err(anyhow!("spotify lyrics: {error}"))
            }
        }
    }

    /// The track's album cover, which the lyrics request names.
    async fn album_cover(&self, id: &SpotifyId) -> Option<FileId> {
        let uri = SpotifyUri::Track { id: *id };
        match MetadataTrack::get(&self.session, &uri).await {
            Ok(track) => track.album.covers.first().map(|cover| cover.id),
            Err(error) => {
                log::debug!("no cover to ask for lyrics with: {error}");
                None
            }
        }
    }

    /// Account playlist tree in Spotify order, including folder markers,
    /// and which of its playlists the account may add songs to.
    pub async fn rootlist(&self) -> Result<Rootlist> {
        let mut uris = Vec::new();
        let mut editable = std::collections::BTreeSet::new();
        for contents in crate::session_reads::rootlist(&self.session).await? {
            editable.extend(editable_uris(&contents));
            uris.extend(contents.items.into_iter().filter_map(|item| item.uri));
        }
        Ok(Rootlist {
            entries: parse_rootlist(&uris),
            editable,
        })
    }

    /// The streaming session, for reads that need no Web API quota.
    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn shutdown(&self) {
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.spirc.shutdown();
        self.player.stop();
    }

    /// Ends the session but leaves the player playing, for an engine that
    /// is not kept while the song it carries is (#268).
    pub fn close_session(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = self.spirc.shutdown();
    }

    pub fn resume_point(&self) -> Option<PlaybackResume> {
        if let Some(snapshot) = self.spirc.disconnected_playback() {
            return Some(PlaybackResume::Session(snapshot));
        }
        self.interrupted().map(|interrupted| {
            PlaybackResume::Track(LoadSpec {
                uris: vec![interrupted.uri],
                position_ms: interrupted.position_ms,
                play: interrupted.playing,
                ..LoadSpec::default()
            })
        })
    }

    pub(crate) fn recovery_point(&self) -> Option<RecoveryPoint> {
        let playback = self.resume_point()?;
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        Some(RecoveryPoint {
            playback,
            unavailable_tracks: Arc::clone(&state.unavailable_tracks),
        })
    }

    pub fn resume(&self, resume: PlaybackResume) -> Result<()> {
        self.recover(resume.into())
    }

    pub(crate) fn recover(&self, point: RecoveryPoint) -> Result<()> {
        let now = self.carrying().then(|| self.keep_player().now()).flatten();
        self.stop_carrying();
        match resume_from(point.playback, now.as_ref()) {
            PlaybackResume::Session(snapshot) => {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                self.spirc.restore_playback(snapshot)?;
                state.unavailable_tracks = point.unavailable_tracks;
                Ok(())
            }
            PlaybackResume::Track(spec) => self.send_command(PlayerCommand::Load(spec), None),
        }
    }

    pub fn command(&self, command: PlayerCommand) -> Result<()> {
        self.command_with_origin(command, None)
    }

    pub(crate) fn command_with_origin(
        &self,
        command: PlayerCommand,
        origin_request: Option<u64>,
    ) -> Result<()> {
        if matches!(command, PlayerCommand::Load(_) | PlayerCommand::Transfer) {
            // Something else chosen replaces the song a dropped session left.
            self.stop_carrying();
        }
        let interrupts_audio = command_interrupts_audio(
            &self.state.lock().unwrap_or_else(|p| p.into_inner()),
            &command,
        );
        if interrupts_audio {
            self.audio.interrupt();
        }
        let result = self.send_command(command, origin_request);
        if interrupts_audio && result.is_err() {
            self.audio.stopped();
        }
        result
    }

    fn send_command(&self, command: PlayerCommand, origin_request: Option<u64>) -> Result<()> {
        let spirc = &self.spirc;
        match command {
            PlayerCommand::Toggle => spirc.play_pause()?,
            PlayerCommand::Next => spirc.next()?,
            PlayerCommand::Previous => spirc.prev()?,
            PlayerCommand::ClearQueue => spirc.clear_queue()?,
            PlayerCommand::AddToQueue(uri) => spirc.add_to_queue(SpotifyUri::from_uri(&uri)?)?,
            PlayerCommand::Seek(position_ms) => spirc.set_position_ms(position_ms)?,
            PlayerCommand::Volume(volume) => self.note_volume(volume, false)?,
            PlayerCommand::VolumePreview(volume) => self.note_volume(volume, true)?,
            PlayerCommand::Shuffle(enabled) => spirc.shuffle(enabled)?,
            PlayerCommand::Repeat(mode) => match mode {
                RepeatMode::Off => {
                    spirc.repeat_track(false)?;
                    spirc.repeat(false)?;
                }
                RepeatMode::Context => {
                    spirc.repeat_track(false)?;
                    spirc.repeat(true)?;
                }
                RepeatMode::Track => {
                    spirc.repeat(false)?;
                    spirc.repeat_track(true)?;
                }
            },
            PlayerCommand::Transfer => spirc.transfer(None)?,
            PlayerCommand::Load(spec) => {
                let playing_track = spec
                    .offset_uri
                    .clone()
                    .map(PlayingTrack::Uri)
                    .or_else(|| spec.offset_index.map(PlayingTrack::Index));
                // A load resets librespot's options, including repeat. Pass
                // the user's preference even when shuffle is off.
                let repeat = self.state.lock().unwrap_or_else(|p| p.into_inner()).repeat;
                let context_options = Some(spec.context_options(repeat));
                let options = LoadRequestOptions {
                    start_playing: spec.play,
                    seek_to: spec.position_ms,
                    playing_track,
                    context_options,
                };
                let expected = spec
                    .offset_uri
                    .as_deref()
                    .or_else(|| {
                        spec.uris
                            .get(spec.offset_index.unwrap_or(0) as usize)
                            .map(String::as_str)
                    })
                    .or_else(|| {
                        spec.context_uri.as_deref().filter(|uri| {
                            uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:")
                        })
                    })
                    .map(Arc::from);
                let request = if let Some(context) = spec.context_uri {
                    LoadRequest::from_context_uri(context, options)
                } else if !spec.uris.is_empty() {
                    LoadRequest::from_tracks(spec.uris, options)
                } else {
                    anyhow::bail!("nothing to play");
                };
                // Record the dispatch before the player event loop can publish a new request.
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                spirc.activate()?;
                spirc.load(request)?;
                state.submitted_start = origin_request;
                state.submitted_first_track = expected;
            }
        }
        Ok(())
    }
}

/// What to pick up: `resume` as it was when the session dropped, or where a
/// song the player carried through the reconnect is `now`.
fn resume_from(resume: PlaybackResume, now: Option<&Interrupted>) -> PlaybackResume {
    let Some(now) = now else {
        return resume;
    };
    match resume {
        PlaybackResume::Session(snapshot) => {
            PlaybackResume::Session(Arc::new(snapshot.at_position(now.position_ms, now.playing)))
        }
        PlaybackResume::Track(mut spec) => {
            if spec.uris.first() == Some(&now.uri) {
                spec.position_ms = now.position_ms;
                spec.play = now.playing;
            }
            PlaybackResume::Track(spec)
        }
    }
}

/// The session is gone. librespot's player does not stop with it, so a
/// song playing or paused stays as it is until the next session takes it
/// over or the player is stopped (#268); a shutdown asked for stops it.
fn session_ended(state: &mut LocalState, shut_down: bool) {
    state.connected = false;
    if shut_down || !matches!(state.playback, Playback::Playing | Playback::Paused) {
        state.playback = Playback::Stopped;
        state.loading = false;
        state.pending_load_position_ms = None;
        state.position_at = None;
    }
}

fn command_interrupts_audio(state: &LocalState, command: &PlayerCommand) -> bool {
    state.playback == Playback::Playing
        && matches!(
            command,
            PlayerCommand::Next | PlayerCommand::Previous | PlayerCommand::Load(_)
        )
}

/// Builds the audio sink and chooses where volume is applied.
///
/// The default sink opens the device on playback and reports errors instead
/// of panicking. It applies volume at output so changes affect queued audio.
/// It is the only sink: librespot's own backends are not built in.
type SinkAndVolume = (
    Box<dyn FnOnce() -> Box<dyn Sink> + Send>,
    Box<dyn VolumeGetter + Send>,
);

fn sink_builder(
    config: &EngineConfig,
    state: Arc<Mutex<LocalState>>,
    notify: Notify,
    mixer: &Arc<dyn Mixer>,
    normalisation: Arc<std::sync::atomic::AtomicU64>,
    audio: Arc<AudioControl>,
) -> SinkAndVolume {
    let device = config.audio_device.clone();
    let buffer_ms = config.buffer_ms;
    let tap = Arc::clone(&config.tap);
    let eq = Arc::clone(&config.eq);
    let notify_device = Arc::clone(&notify);
    let report: ErrorHook = Arc::new(move |message: String| {
        let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
        current.error = Some(message);
        notify(EngineEvent::State(current.clone()));
    });
    let saved: DeviceHook = Arc::new(move |name, id| {
        notify_device(EngineEvent::AudioDevice {
            name,
            id: id.as_str().to_string(),
        });
    });
    let volume = mixer.get_soft_volume();
    // The output applies volume to queued audio. The wrapper reads the same
    // value to calculate the pre-volume limiter ceiling.
    let ceiling = mixer.get_soft_volume();
    (
        Box::new(move || {
            let sink = Box::new(
                RodioSink::new(device, report, volume, buffer_ms, Arc::clone(&audio))
                    .on_device(saved),
            );
            Box::new(Tapped::new(
                sink,
                audio,
                tap,
                ceiling,
                false,
                eq,
                normalisation,
            )) as Box<dyn Sink>
        }),
        Box::new(NoOpVolume),
    )
}

/// What an engine is heard at, for the engine that replaces it.
#[derive(Clone)]
pub(crate) struct Heard {
    state: Arc<Mutex<LocalState>>,
}

impl Heard {
    /// The level set last, which the state holds exactly: a level set here
    /// goes into the state with the mixer, and Connect reports every other
    /// change of the level.
    pub(crate) fn level(&self) -> u16 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).volume
    }

    /// An engine heard at `volume`, for tests that have no engine.
    #[cfg(test)]
    pub(crate) fn at(volume: u16) -> Self {
        Self {
            state: Arc::new(Mutex::new(LocalState {
                volume,
                ..LocalState::default()
            })),
        }
    }
}

/// Connect retains the collection URI when playback reaches recommendations.
/// Its current track's provider identifies that transition.
async fn watch_autoplay(
    mut playback: tokio::sync::watch::Receiver<Option<PlayerState>>,
    state: Arc<Mutex<LocalState>>,
    notify: Notify,
    closing: Arc<std::sync::atomic::AtomicBool>,
) {
    while playback.changed().await.is_ok() {
        let autoplay = playback.borrow_and_update().as_ref().and_then(|playback| {
            playback
                .track
                .as_ref()
                .filter(|track| track.provider == "autoplay")
                .map(|track| track.uri.clone())
        });
        let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
        // A replacement session may already be using the same player.
        if closing.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if set(&mut current.autoplay_track, autoplay) {
            notify(EngineEvent::State(current.clone()));
        }
    }
}

/// Connect preserves the leading manual rows across a list load and consumes
/// them before the list when Unavailable advances playback. Queue changes and
/// load IDs arrive on the same ordered player channel.
#[derive(Default)]
struct RecoveryQueue {
    manual: VecDeque<ManualOccurrence>,
    refreshed: bool,
    advancing: bool,
    selected: Option<ManualOccurrence>,
    collection_start: Option<CollectionStart>,
    spent: HashSet<u64>,
    generation: u64,
}

struct CollectionStart {
    first: Option<Arc<str>>,
}

struct ManualOccurrence {
    uri: String,
    local_id: Option<u64>,
}

impl RecoveryQueue {
    fn replace(&mut self, next: &[librespot_playback::player::QueueTrack], view: &QueueView) {
        let prefix = next.iter().take_while(|row| row.provider == "queue");
        if self.generation < view.generation && prefix.clone().next().is_none() {
            // ClearQueue emits an empty manual prefix before the rebuilt rows.
            self.generation += 1;
        }
        // Keep the same bindings across snapshots. A row can disappear from
        // the native prefix before the UI has processed the corresponding debit.
        let mut retained: HashMap<_, VecDeque<_>> = HashMap::new();
        let mut bound = HashSet::new();
        for row in self.manual.drain(..) {
            bound.extend(row.local_id);
            retained.entry(row.uri).or_default().push_back(row.local_id);
        }
        bound.extend(self.selected.as_ref().and_then(|row| row.local_id));
        let mut local: HashMap<&str, VecDeque<u64>> = HashMap::new();
        let mut still_spent = HashSet::new();
        for row in &view.rows {
            if self.spent.contains(&row.id) {
                still_spent.insert(row.id);
            } else if self.generation == view.generation && !bound.contains(&row.id) {
                local.entry(&row.uri).or_default().push_back(row.id);
            }
        }
        self.spent = still_spent;
        self.manual.extend(prefix.map(|row| {
            let local_id = retained
                .get_mut(&row.uri)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| {
                    local
                        .get_mut(row.uri.as_str())
                        .and_then(VecDeque::pop_front)
                });
            ManualOccurrence {
                uri: row.uri.clone(),
                local_id,
            }
        }));
        self.refreshed = true;
    }

    fn begin_load(&mut self, same_start: bool, collection_start: Option<CollectionStart>) {
        self.collection_start = collection_start;
        self.selected = if self.advancing && same_start {
            self.manual.pop_front()
        } else {
            if !self.refreshed && self.collection_start.is_none() {
                self.manual.clear();
            }
            None
        };
        self.advancing = false;
        self.refreshed = false;
    }

    fn unavailable(&mut self, uri: &str, advances: bool) -> (usize, Vec<u64>) {
        let mut ids = Vec::new();
        let before = self.manual.len();
        self.manual.retain(|row| {
            if row.uri != uri {
                return true;
            }
            ids.extend(row.local_id);
            false
        });
        let mut count = before - self.manual.len();
        if advances
            && self.selected.as_ref().is_some_and(|row| row.uri == uri)
            && let Some(row) = self.selected.take()
        {
            count += 1;
            ids.extend(row.local_id);
        }
        self.advancing |= advances;
        self.spent.extend(ids.iter().copied());
        (count, ids)
    }

    fn stopped(&mut self) {
        self.manual.clear();
        self.selected = None;
        self.collection_start = None;
        self.advancing = false;
        self.refreshed = false;
        // The player can return to the same queue editor after a stop.
        // Keep the last acknowledged rewrite and already charged IDs.
    }

    fn started(&mut self, uri: &str) -> Option<ManualOccurrence> {
        let played = self.selected.take().filter(|row| row.uri == uri);
        self.advancing = played.is_some();
        if self
            .collection_start
            .take()
            .is_some_and(|start| start.first.as_deref().is_none_or(|first| first == uri))
        {
            // A direct context load preserves every manual occurrence.
            self.refreshed = true;
        } else if !self.advancing && !self.refreshed {
            if self.manual.front().is_some_and(|row| row.uri == uri) {
                // This candidate cannot be reused to identify a later native copy.
                self.spent
                    .extend(self.manual.pop_front().and_then(|row| row.local_id));
                self.refreshed = true;
            } else {
                self.manual.clear();
            }
        }
        self.spent
            .extend(played.as_ref().and_then(|row| row.local_id));
        played
    }
}

fn run_events(
    events: tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
    state: Arc<Mutex<LocalState>>,
    notify: Notify,
    audio: Arc<AudioControl>,
) -> impl std::future::Future<Output = ()> + Send {
    let rows = LocalQueueRows::new(events);
    state.lock().unwrap_or_else(|p| p.into_inner()).queue_rows = rows.clone();
    read_events(rows, state, notify, audio)
}

async fn read_events(
    rows: LocalQueueRows,
    state: Arc<Mutex<LocalState>>,
    notify: Notify,
    audio: Arc<AudioControl>,
) {
    let mut play_request_id = None;
    let mut request_boundary = None;
    let mut queue = RecoveryQueue::default();
    while let Some((event, view)) = rows.next().await {
        if let PlayerEvent::SetQueue { next_tracks, .. } = &event {
            queue.replace(next_tracks, &view);
            continue;
        }
        if let PlayerEvent::PlayRequestIdChanged {
            play_request_id: next,
        } = &event
        {
            if play_request_id != Some(*next) {
                play_request_id = Some(*next);
                let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
                let same_start =
                    request_boundary.is_some() && request_boundary == current.submitted_start;
                let expected = if !same_start && current.submitted_start.is_some() {
                    Some(CollectionStart {
                        first: current.submitted_first_track.clone(),
                    })
                } else {
                    None
                };
                queue.begin_load(same_start, expected);
                request_boundary = current.submitted_start;
                current.native_load = Some(NativeLoad {
                    id: *next,
                    loading_uri: None,
                });
                current.pending_load_position_ms = None;
            }
            continue;
        }
        if let (Some(current), Some(incoming)) = (play_request_id, event.get_play_request_id())
            && current != incoming
        {
            continue;
        }
        if matches!(
            event,
            PlayerEvent::Stopped { .. } | PlayerEvent::SessionDisconnected { .. }
        ) {
            queue.stopped();
        }
        audio.handle_player_event(&event);
        // Publish while holding the state lock, so the Connect watcher
        // and audio events reach the app in the order they updated it.
        let mut current = state.lock().unwrap_or_else(|p| p.into_inner());
        if let PlayerEvent::TrackChanged { audio_item } = &event {
            let played = queue.started(&audio_item.uri);
            current.queued_after_unavailable = played.is_some();
            current.played_manual_row = played.and_then(|row| row.local_id);
        }
        if let Some(mut snapshot) = event_snapshot(&mut current, event, request_boundary) {
            if let Some(uri) = &snapshot.failed_load_uri
                && snapshot.failure_effect != LoadFailureEffect::Stop
            {
                (snapshot.removed_manual_copies, snapshot.removed_manual_rows) = queue.unavailable(
                    uri,
                    snapshot.failure_effect == LoadFailureEffect::SkipUnavailable,
                );
            }
            notify(EngineEvent::State(snapshot));
        }
    }
}

pub(crate) fn event_snapshot(
    state: &mut LocalState,
    event: PlayerEvent,
    request_boundary: Option<u64>,
) -> Option<LocalState> {
    if matches!(event, PlayerEvent::TrackChanged { .. }) {
        state.occurrence_watermark = request_boundary;
    }
    let failed_load_uri = match &event {
        PlayerEvent::Unavailable { track_id, .. }
        | PlayerEvent::AudioKeyUnavailable { track_id, .. } => Some(track_id.to_uri()),
        _ => None,
    };
    // A failed speculative preload also emits Unavailable with the playing
    // request's ID. Only the decoder currently loading this URI can advance it.
    let failure_effect = match &event {
        PlayerEvent::Unavailable {
            play_request_id, ..
        } if state.loading
            && state.native_load.as_ref().is_some_and(|load| {
                load.id == *play_request_id
                    && load.loading_uri.as_deref() == failed_load_uri.as_deref()
            }) =>
        {
            LoadFailureEffect::SkipUnavailable
        }
        PlayerEvent::Unavailable { .. } => LoadFailureEffect::PreloadUnavailable,
        _ => LoadFailureEffect::Stop,
    };
    if state.connected
        && failure_effect != LoadFailureEffect::Stop
        && let Some(uri) = &failed_load_uri
        && !state.unavailable_tracks.contains(uri)
    {
        Arc::make_mut(&mut state.unavailable_tracks).insert(uri.clone());
    }
    (apply_event(state, event) || failed_load_uri.is_some()).then(|| LocalState {
        failure_watermark: failed_load_uri.as_ref().and(request_boundary),
        failure_effect,
        failed_load_uri,
        ..state.clone()
    })
}

fn set<T: PartialEq>(target: &mut T, value: T) -> bool {
    if *target == value {
        false
    } else {
        *target = value;
        true
    }
}

/// Reports a replay's start position as a seek, once.
fn start_replay(state: &mut LocalState) -> bool {
    if std::mem::take(&mut state.replay_pending) {
        state.seek_sequence = state.seek_sequence.wrapping_add(1);
        true
    } else {
        false
    }
}

pub(crate) fn apply_event(state: &mut LocalState, event: PlayerEvent) -> bool {
    match event {
        PlayerEvent::Stopped { .. } => {
            let mut changed = set(&mut state.playback, Playback::Stopped);
            changed |= set(&mut state.loading, false);
            state.pending_load_position_ms = None;
            changed |= set(&mut state.position_ms, 0);
            changed |= set(&mut state.position_at, None);
            changed
        }
        PlayerEvent::Loading { position_ms, track_id, play_request_id } => {
            let changed_load = set(&mut state.native_load, Some(NativeLoad {
                id: play_request_id,
                loading_uri: Some(track_id.to_uri().into()),
            }));
            // Loading can still display the old track. Freeze its position and
            // keep the new offset for the occurrence that TrackChanged identifies.
            let shown_position = if state.track.is_some() { state.position_now() } else { position_ms };
            state.pending_load_position_ms = Some(position_ms);
            let mut changed = if state.playback == Playback::Stopped {
                set(&mut state.playback, Playback::Loading)
            } else {
                false
            };
            changed |= changed_load;
            changed |= set(&mut state.loading, true);
            changed |= set(&mut state.position_ms, shown_position);
            changed |= set(&mut state.position_at, None);
            changed |= set(&mut state.error, None);
            changed
        }
        PlayerEvent::Playing { position_ms, .. } => {
            state.pending_load_position_ms = None;
            set(&mut state.playback, Playback::Playing);
            set(&mut state.position_ms, position_ms);
            state.position_at = Some(Instant::now());
            state.loading = false;
            start_replay(state);
            true
        }
        PlayerEvent::Paused { position_ms, .. } => {
            state.pending_load_position_ms = None;
            let mut changed = set(&mut state.playback, Playback::Paused);
            changed |= set(&mut state.loading, false);
            changed |= set(&mut state.position_ms, position_ms);
            changed |= set(&mut state.position_at, None);
            changed | start_replay(state)
        }
        PlayerEvent::PositionCorrection { position_ms, .. }
        | PlayerEvent::PositionChanged { position_ms, .. } => {
            state.position_ms = position_ms;
            if state.playback == Playback::Playing {
                state.position_at = Some(Instant::now());
            }
            true
        }
        PlayerEvent::Seeked { position_ms, .. } => {
            state.position_ms = position_ms;
            if state.playback == Playback::Playing {
                state.position_at = Some(Instant::now());
            }
            state.seek_sequence = state.seek_sequence.wrapping_add(1);
            true
        }
        PlayerEvent::TrackChanged { audio_item } => {
            if let Some(position) = state.pending_load_position_ms.take() {
                state.position_ms = position;
                state.position_at = None;
            }
            let track = local_track(&audio_item);
            state.replay_pending = state
                .track
                .as_ref()
                .is_some_and(|previous| previous.uri == track.uri);
            state.track = Some(track);
            state.error = None;
            // librespot emits this when a loaded track starts, including a
            // repeat whose URI and metadata are identical to the previous play.
            state.track_sequence = state.track_sequence.wrapping_add(1);
            true
        }
        PlayerEvent::Unavailable { track_id, .. } => {
            state.pending_load_position_ms = None;
            // A failed load never reaches Playing, so nothing else would
            // turn the spinner off.
            let mut changed = set(
                &mut state.error,
                Some(format!(
                    "This item isn't available: {}",
                    track_id.to_uri()
                )),
            );
            changed |= set(&mut state.loading, false);
            changed
        }
        PlayerEvent::AudioKeyUnavailable { .. } => {
            state.pending_load_position_ms = None;
            let mut changed = set(&mut state.error, Some(AUDIO_KEY_REFUSED.into()));
            changed |= set(&mut state.loading, false);
            changed
        }
        PlayerEvent::VolumeChanged { volume } => set(&mut state.volume, volume),
        PlayerEvent::SessionConnected { user_name, .. } => {
            let mut changed = set(&mut state.connected, true);
            changed |= set(&mut state.username, user_name);
            changed
        }
        // In librespot this event means the Connect device became inactive,
        // usually because another device took over. The engine session is
        // still alive, and `Load` activates it again before starting a track.
        PlayerEvent::SessionDisconnected { .. } => set(&mut state.active_client, String::new()),
        PlayerEvent::SessionClientChanged { client_name, .. } => {
            set(&mut state.active_client, client_name)
        }
        PlayerEvent::ShuffleChanged { shuffle } => set(&mut state.shuffle, shuffle),
        PlayerEvent::RepeatChanged { context, track } => {
            let mode = if track {
                RepeatMode::Track
            } else if context {
                RepeatMode::Context
            } else {
                RepeatMode::Off
            };
            set(&mut state.repeat, mode)
        }
        PlayerEvent::Preloading { .. }
        | PlayerEvent::TimeToPreloadNextTrack { .. }
        | PlayerEvent::EndOfTrack { .. }
        | PlayerEvent::PlayRequestIdChanged { .. }
        | PlayerEvent::AutoPlayChanged { .. }
        | PlayerEvent::FilterExplicitContentChanged { .. }
        // The ordered event reader accounts for the native queue before projecting state.
        | PlayerEvent::SetQueue { .. } => false,
    }
}

fn local_track(item: &AudioItem) -> LocalTrack {
    let (artists, album, is_episode) = match &item.unique_fields {
        UniqueFields::Track { artists, album, .. } => (
            artists
                .iter()
                .map(|artist| {
                    let uri = Some(artist.id.to_uri());
                    ArtistRef {
                        id: uri
                            .as_deref()
                            .and_then(crate::util::uri_id)
                            .map(str::to_string),
                        name: artist.name.clone(),
                        uri,
                    }
                })
                .collect(),
            album.clone(),
            false,
        ),
        UniqueFields::Episode { show_name, .. } => (
            vec![ArtistRef {
                name: show_name.clone(),
                ..ArtistRef::default()
            }],
            show_name.clone(),
            true,
        ),
        UniqueFields::Local { artists, album, .. } => (
            artists
                .iter()
                .map(|name| ArtistRef {
                    name: name.clone(),
                    ..ArtistRef::default()
                })
                .collect(),
            album.clone().unwrap_or_default(),
            false,
        ),
    };
    let mut covers: Vec<_> = item.covers.iter().collect();
    covers.sort_by_key(|cover| std::cmp::Reverse(cover.width));
    let art_url = covers.first().map(|cover| cover.url.clone());
    let art_small_url = covers
        .iter()
        .rev()
        .find(|cover| cover.width >= 64)
        .or(covers.last())
        .map(|cover| cover.url.clone());
    LocalTrack {
        uri: item.uri.clone(),
        title: item.name.clone(),
        artists,
        album,
        art_url,
        art_small_url,
        duration_ms: item.duration_ms,
        is_episode,
    }
}

/// The account's playlist tree, and what Spotify lets the account do to
/// the playlists in it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rootlist {
    /// The rows in Spotify's order, folder markers included.
    pub entries: Vec<RootlistEntry>,
    /// Playlists the account may add songs to, by URI, as Spotify's own
    /// permission service decorates the rootlist. The Web API's
    /// `collaborative` flag stays false for a playlist shared by
    /// invitation, so this is the only word on those.
    pub editable: std::collections::BTreeSet<String>,
}

/// The playlists in one rootlist page the account may add songs to, read
/// from the `capabilities` Spotify puts beside each row.
pub fn editable_uris(
    contents: &librespot_protocol::playlist4_external::ListItems,
) -> impl Iterator<Item = String> + '_ {
    contents
        .items
        .iter()
        .zip(&contents.meta_items)
        .filter(|(_, meta)| meta.capabilities.can_edit_items())
        .filter_map(|(item, _)| item.uri.clone())
}

/// One row of the account's playlist tree.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RootlistEntry {
    /// A playlist, by its URI.
    Playlist(String),
    /// A folder opens; everything until its end sits inside it.
    FolderStart {
        id: String,
        name: String,
    },
    FolderEnd,
}

/// The rootlist's rows from its URIs: playlists pass through, and the
/// `start-group`/`end-group` markers Spotify brackets folders with become
/// folder rows, their names percent-decoded.
pub fn parse_rootlist(uris: &[String]) -> Vec<RootlistEntry> {
    let mut entries = Vec::new();
    let mut depth = 0usize;
    for uri in uris {
        if let Some(rest) = uri.strip_prefix("spotify:start-group:") {
            let (id, name) = match rest.split_once(':') {
                Some((id, name)) => (id.to_string(), decode_folder_name(name)),
                None => (rest.to_string(), String::new()),
            };
            entries.push(RootlistEntry::FolderStart { id, name });
            depth += 1;
        } else if uri.starts_with("spotify:end-group:") {
            if depth > 0 {
                entries.push(RootlistEntry::FolderEnd);
                depth -= 1;
            }
        } else if uri.starts_with("spotify:playlist:") {
            entries.push(RootlistEntry::Playlist(uri.clone()));
        }
    }
    // A folder Spotify never closed still closes here.
    entries.extend(std::iter::repeat_n(RootlistEntry::FolderEnd, depth));
    entries
}

/// Folder names arrive percent-encoded, with `+` for a space.
fn decode_folder_name(encoded: &str) -> String {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            // The digits are read from the bytes this loop is already
            // walking. Taking them by slicing the text instead put the end
            // of the slice two bytes past a `%`, which is inside a character
            // whenever the next one is not ASCII: a panic rather than the
            // parse error the arm below is written for, on exactly the names
            // that arm exists for.
            b'%' if i + 2 < bytes.len() => {
                let digit = |byte: u8| (byte as char).to_digit(16);
                match (digit(bytes[i + 1]), digit(bytes[i + 2])) {
                    (Some(high), Some(low)) => {
                        out.push((high << 4 | low) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The request Spotify's own client makes for a track's lyrics, which names
/// the album cover. Every lookup without the cover came back 404, so it stays
/// only for a track whose cover could not be read.
fn lyrics_endpoint(id: &SpotifyId, cover: Option<&FileId>) -> String {
    let track = id.to_base62();
    let query = "format=json&vocalRemoval=false&market=from_token";
    match cover {
        Some(cover) => {
            format!("/color-lyrics/v2/track/{track}/image/spotify:image:{cover}?{query}")
        }
        None => format!("/color-lyrics/v2/track/{track}?{query}"),
    }
}

/// What came back for a lyrics request, and what to log of it: its shape and
/// size, never its words.
fn read_lyrics(bytes: &[u8]) -> (Option<serde_json::Value>, String) {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return (None, format!("unparseable, {} bytes", bytes.len()));
    };
    let lines = json
        .get("lyrics")
        .and_then(|lyrics| lyrics.get("lines"))
        .and_then(|lines| lines.as_array())
        .map(Vec::len);
    let outcome = match lines {
        Some(lines) => format!("found, {lines} lines"),
        None => format!("no lines in the answer, {} bytes", bytes.len()),
    };
    (Some(json), outcome)
}

#[cfg(test)]
pub(crate) use tests::replay_unavailable_start;

#[cfg(test)]
mod tests {
    #[test]
    fn loading_another_song_keeps_repeat_with_or_without_shuffle() {
        for shuffle in [None, Some(false), Some(true)] {
            for mode in [RepeatMode::Off, RepeatMode::Context, RepeatMode::Track] {
                let mut spec = LoadSpec {
                    shuffle,
                    ..LoadSpec::default()
                };
                let LoadContextOptions::Options(options) = spec.context_options(mode) else {
                    panic!("ordinary playback must supply repeat options");
                };
                assert_eq!(options.shuffle, shuffle.unwrap_or(false));
                assert_eq!(options.repeat, mode == RepeatMode::Context);
                assert_eq!(options.repeat_track, mode == RepeatMode::Track);

                // A user's new preference wins over an older player event,
                // including turning repeat off immediately before a load.
                spec.repeat = Some(mode);
                let LoadContextOptions::Options(options) = spec.context_options(mode.next()) else {
                    panic!("ordinary playback must supply repeat options");
                };
                assert_eq!(options.repeat, mode == RepeatMode::Context);
                assert_eq!(options.repeat_track, mode == RepeatMode::Track);
            }
        }
        assert!(matches!(
            LoadSpec {
                autoplay: true,
                ..LoadSpec::default()
            }
            .context_options(RepeatMode::Context),
            LoadContextOptions::Autoplay
        ));
    }

    #[test]
    fn playback_metadata_preserves_each_artist_id_and_name() {
        use librespot_metadata::artist::{ArtistWithRole, ArtistsWithRole};

        let credits = [
            (
                "spotify:artist:0000000000000000000001",
                "Tyler, the Creator",
            ),
            ("spotify:artist:0000000000000000000002", "Guest"),
        ];
        let item = AudioItem {
            track_id: uri(),
            uri: uri().to_uri(),
            files: Default::default(),
            name: "Song".into(),
            covers: vec![],
            language: vec![],
            duration_ms: 200_000,
            is_explicit: false,
            availability: Ok(()),
            alternatives: None,
            unique_fields: UniqueFields::Track {
                artists: ArtistsWithRole(
                    credits
                        .iter()
                        .map(|(uri, name)| ArtistWithRole {
                            id: librespot_core::SpotifyUri::from_uri(uri).unwrap(),
                            name: (*name).into(),
                            role: Default::default(),
                        })
                        .collect(),
                ),
                album: "Album".into(),
                album_artists: vec![],
                popularity: 0,
                number: 1,
                disc_number: 1,
            },
        };

        let track = local_track(&item);
        assert_eq!(track.artist_names(), "Tyler, the Creator, Guest");
        assert_eq!(track.artists.len(), 2);
        for (artist, (uri, name)) in track.artists.iter().zip(credits) {
            assert_eq!(artist.id.as_deref(), crate::util::uri_id(uri));
            assert_eq!(artist.uri.as_deref(), Some(uri));
            assert_eq!(artist.name, name);
        }
    }

    #[test]
    fn the_rootlist_markers_become_folders() {
        let uris: Vec<String> = [
            "spotify:playlist:aaa",
            "spotify:start-group:f1:Late%20Night+Mix",
            "spotify:playlist:bbb",
            "spotify:playlist:ccc",
            "spotify:end-group:f1",
            "spotify:playlist:ddd",
            "spotify:start-group:f2:Open",
            "spotify:playlist:eee",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let rows = parse_rootlist(&uris);
        assert_eq!(
            rows[0],
            RootlistEntry::Playlist("spotify:playlist:aaa".into())
        );
        assert_eq!(
            rows[1],
            RootlistEntry::FolderStart {
                id: "f1".into(),
                name: "Late Night Mix".into()
            }
        );
        assert_eq!(rows[4], RootlistEntry::FolderEnd);
        // The unclosed folder still closes.
        assert_eq!(rows.last(), Some(&RootlistEntry::FolderEnd));
        assert_eq!(rows.len(), 9);
    }

    #[test]
    fn a_folder_name_with_a_bare_percent_keeps_its_percent() {
        // The decoder already has an answer for a `%` that begins no escape:
        // it keeps the `%` and moves on. That answer could not be reached
        // when the next character was multi-byte, because the two digits
        // were taken by slicing the `&str` and the second byte of a slice
        // that lands inside a character is a panic, not a parse error.
        let uris: Vec<String> = ["spotify:start-group:f1:100%25 \u{c548}\u{b155}"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            parse_rootlist(&uris)[0],
            RootlistEntry::FolderStart {
                id: "f1".into(),
                name: "100% \u{c548}\u{b155}".into()
            }
        );

        // The same shape with nothing to decode at all.
        let raw: Vec<String> = ["spotify:start-group:f2:100% \u{c548}\u{b155}"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            parse_rootlist(&raw)[0],
            RootlistEntry::FolderStart {
                id: "f2".into(),
                name: "100% \u{c548}\u{b155}".into()
            }
        );
    }

    /// A playlist shared by invitation is editable by Spotify's word in the
    /// rootlist, never by the Web API's collaborative flag.
    #[test]
    fn the_rootlist_says_which_playlists_take_songs() {
        use librespot_protocol::playlist_permission::Capabilities;
        use librespot_protocol::playlist4_external::{Item, ListItems, MetaItem};

        // #given
        let mut contents = ListItems::new();
        for (uri, can_edit) in [
            ("spotify:playlist:mine", Some(true)),
            ("spotify:playlist:theirs", Some(false)),
            ("spotify:playlist:shared", Some(true)),
            ("spotify:playlist:undecorated", None),
        ] {
            let mut item = Item::new();
            item.set_uri(uri.to_string());
            contents.items.push(item);
            let mut meta = MetaItem::new();
            if let Some(can_edit) = can_edit {
                let mut capabilities = Capabilities::new();
                capabilities.set_can_edit_items(can_edit);
                meta.capabilities = protobuf::MessageField::some(capabilities);
            }
            contents.meta_items.push(meta);
        }

        // #when
        let editable: Vec<String> = editable_uris(&contents).collect();

        // #then
        assert_eq!(
            editable,
            ["spotify:playlist:mine", "spotify:playlist:shared"]
        );
    }

    use super::*;
    use librespot_core::SpotifyUri;

    /// #268: a dropped session leaves the song playing or paused where it
    /// is, for the next session to pick up; a shutdown stops it.
    #[test]
    fn a_dropped_session_keeps_the_song_and_a_shutdown_stops_it() {
        let playing = LocalState {
            connected: true,
            playback: Playback::Playing,
            track: Some(LocalTrack {
                uri: "spotify:track:left".into(),
                ..LocalTrack::default()
            }),
            position_ms: 61_000,
            position_at: Some(Instant::now()),
            ..LocalState::default()
        };
        for playback in [Playback::Playing, Playback::Paused] {
            let mut dropped = LocalState {
                playback,
                ..playing.clone()
            };
            session_ended(&mut dropped, false);
            assert!(!dropped.connected);
            assert_eq!(dropped.playback, playback);
            assert!(dropped.interrupted().is_some());
        }

        let mut shut = playing.clone();
        session_ended(&mut shut, true);
        assert_eq!(shut.playback, Playback::Stopped);
        assert_eq!(shut.position_at, None);

        let mut loading = LocalState {
            playback: Playback::Loading,
            loading: true,
            ..playing
        };
        session_ended(&mut loading, false);
        assert_eq!(loading.playback, Playback::Stopped);
        assert!(!loading.loading);
    }

    /// #268: the pickup of a song the player carried through the reconnect
    /// starts where the song has got to, as it plays now; another song's
    /// pickup is left as it was.
    #[test]
    fn a_carried_song_is_picked_up_where_it_has_got_to() {
        let spec = LoadSpec {
            uris: vec!["spotify:track:left".into()],
            position_ms: 42_000,
            play: true,
            ..LoadSpec::default()
        };
        let now = Interrupted {
            uri: "spotify:track:left".into(),
            position_ms: 47_500,
            playing: false,
        };
        let PlaybackResume::Track(picked) =
            resume_from(PlaybackResume::Track(spec.clone()), Some(&now))
        else {
            panic!("a track pickup stays one");
        };
        assert_eq!((picked.position_ms, picked.play), (47_500, false));

        let elsewhere = Interrupted {
            uri: "spotify:track:other".into(),
            ..now
        };
        let PlaybackResume::Track(kept) =
            resume_from(PlaybackResume::Track(spec.clone()), Some(&elsewhere))
        else {
            panic!("a track pickup stays one");
        };
        assert_eq!(kept, spec);

        let PlaybackResume::Track(untouched) =
            resume_from(PlaybackResume::Track(spec.clone()), None)
        else {
            panic!("a track pickup stays one");
        };
        assert_eq!(untouched, spec);
    }

    fn uri() -> SpotifyUri {
        SpotifyUri::from_uri("spotify:track:14XWXWv5FoCbFzLksawpEe").unwrap()
    }

    fn interlude() -> AudioItem {
        AudioItem {
            track_id: uri(),
            uri: uri().to_uri(),
            files: Default::default(),
            name: "Short interlude".into(),
            covers: vec![],
            language: vec![],
            duration_ms: 40_000,
            is_explicit: false,
            availability: Ok(()),
            alternatives: None,
            unique_fields: UniqueFields::Track {
                artists: librespot_metadata::artist::ArtistsWithRole(vec![]),
                album: "Album".into(),
                album_artists: vec![],
                popularity: 0,
                number: 1,
                disc_number: 1,
            },
        }
    }

    #[test]
    fn each_loaded_track_has_a_new_history_sequence_but_seek_and_pause_do_not() {
        let item = interlude();
        let mut state = LocalState::default();
        for sequence in [1, 2] {
            assert!(apply_event(
                &mut state,
                PlayerEvent::TrackChanged {
                    audio_item: Box::new(item.clone())
                }
            ));
            assert_eq!(state.track_sequence, sequence);
            for event in [
                PlayerEvent::Playing {
                    play_request_id: sequence,
                    track_id: uri(),
                    position_ms: 0,
                },
                PlayerEvent::Paused {
                    play_request_id: sequence,
                    track_id: uri(),
                    position_ms: 20_000,
                },
                PlayerEvent::Seeked {
                    play_request_id: sequence,
                    track_id: uri(),
                    position_ms: 0,
                },
                PlayerEvent::Playing {
                    play_request_id: sequence,
                    track_id: uri(),
                    position_ms: 0,
                },
            ] {
                apply_event(&mut state, event);
                assert_eq!(state.track_sequence, sequence);
            }
        }
    }

    /// A track on repeat plays again with the same metadata, so only a
    /// seek tells media controls that the position went back to the start
    /// (#587). The position arrives with `Playing`, after `TrackChanged`.
    #[test]
    fn a_replay_of_the_same_track_reports_its_start_as_a_seek() {
        let mut state = LocalState::default();
        apply_event(
            &mut state,
            PlayerEvent::TrackChanged {
                audio_item: Box::new(interlude()),
            },
        );
        apply_event(
            &mut state,
            PlayerEvent::Playing {
                play_request_id: 1,
                track_id: uri(),
                position_ms: 0,
            },
        );
        let first_play = state.seek_sequence;
        apply_event(
            &mut state,
            PlayerEvent::PositionChanged {
                play_request_id: 1,
                track_id: uri(),
                position_ms: 39_900,
            },
        );

        apply_event(
            &mut state,
            PlayerEvent::TrackChanged {
                audio_item: Box::new(interlude()),
            },
        );
        assert_eq!(
            state.seek_sequence, first_play,
            "the start position is not known yet"
        );
        apply_event(
            &mut state,
            PlayerEvent::Playing {
                play_request_id: 2,
                track_id: uri(),
                position_ms: 0,
            },
        );
        assert_eq!(state.seek_sequence, first_play + 1);
        assert_eq!(state.position_ms, 0);

        apply_event(
            &mut state,
            PlayerEvent::Paused {
                play_request_id: 2,
                track_id: uri(),
                position_ms: 1_000,
            },
        );
        assert_eq!(state.seek_sequence, first_play + 1, "reported once");
    }
    #[test]
    fn position_interpolates_only_while_playing() {
        let mut state = LocalState {
            playback: Playback::Paused,
            position_ms: 5_000,
            position_at: Some(Instant::now() - Duration::from_secs(2)),
            ..LocalState::default()
        };
        assert_eq!(state.position_now(), 5_000);
        state.playback = Playback::Playing;
        assert!(state.position_now() >= 7_000);
    }

    #[test]
    fn a_loading_offset_belongs_to_the_replacement_track() {
        let mut state = LocalState {
            connected: true,
            playback: Playback::Paused,
            position_ms: 60_000,
            track: Some(LocalTrack {
                uri: "spotify:track:previous".into(),
                duration_ms: 180_000,
                ..Default::default()
            }),
            ..Default::default()
        };
        apply_event(
            &mut state,
            PlayerEvent::Loading {
                play_request_id: 7,
                track_id: uri(),
                position_ms: 3_000,
            },
        );
        let actual = state.interrupted().unwrap();
        assert_eq!(
            (actual.uri.as_str(), actual.position_ms),
            ("spotify:track:previous", 60_000)
        );
        apply_event(
            &mut state,
            PlayerEvent::TrackChanged {
                audio_item: Box::new(interlude()),
            },
        );
        assert_eq!(state.track.as_ref().unwrap().uri, uri().to_uri());
        assert_eq!(state.position_ms, 3_000);
        apply_event(
            &mut state,
            PlayerEvent::Paused {
                play_request_id: 7,
                track_id: uri(),
                position_ms: 9_000,
            },
        );
        assert_eq!(state.position_ms, 9_000);
    }

    #[test]
    fn loading_keeps_a_playing_state_visible() {
        let mut state = LocalState {
            playback: Playback::Playing,
            ..LocalState::default()
        };
        apply_event(
            &mut state,
            PlayerEvent::Loading {
                play_request_id: 1,
                track_id: uri(),
                position_ms: 0,
            },
        );
        assert_eq!(state.playback, Playback::Playing);
    }

    /// Every skip and end-of-track advance loads while the previous track
    /// still shows as playing. The load itself is carried by `loading`, so
    /// the button spinner follows the engine without flipping the transport.
    #[test]
    fn a_mid_song_load_marks_the_state_loading_until_it_starts() {
        let mut state = LocalState {
            playback: Playback::Playing,
            ..LocalState::default()
        };
        assert!(apply_event(
            &mut state,
            PlayerEvent::Loading {
                play_request_id: 2,
                track_id: uri(),
                position_ms: 30_000,
            },
        ));
        assert_eq!(state.playback, Playback::Playing);
        assert!(state.loading);

        apply_event(
            &mut state,
            PlayerEvent::Playing {
                play_request_id: 2,
                track_id: uri(),
                position_ms: 0,
            },
        );
        assert!(!state.loading);

        apply_event(
            &mut state,
            PlayerEvent::Loading {
                play_request_id: 3,
                track_id: uri(),
                position_ms: 0,
            },
        );
        assert!(state.loading);
        apply_event(
            &mut state,
            PlayerEvent::Stopped {
                play_request_id: 3,
                track_id: uri(),
            },
        );
        assert!(!state.loading);

        // A load that fails has no Playing to clear the spinner, so the
        // failure events must do it themselves.
        for failure in 4..=5 {
            apply_event(
                &mut state,
                PlayerEvent::Loading {
                    play_request_id: failure,
                    track_id: uri(),
                    position_ms: 0,
                },
            );
            assert!(state.loading);
            let failed = if failure == 4 {
                PlayerEvent::Unavailable {
                    play_request_id: failure,
                    track_id: uri(),
                }
            } else {
                PlayerEvent::AudioKeyUnavailable {
                    play_request_id: failure,
                    track_id: uri(),
                }
            };
            let snapshot =
                event_snapshot(&mut state, failed, Some(17)).expect("a load failure is published");
            assert_eq!(snapshot.failed_load_uri, Some(uri().to_uri()));
            assert_eq!(snapshot.failure_watermark, Some(17));
            assert_eq!(
                snapshot.failure_effect,
                if failure == 4 {
                    LoadFailureEffect::SkipUnavailable
                } else {
                    LoadFailureEffect::Stop
                }
            );
            assert_eq!(state.failure_effect, LoadFailureEffect::Stop);
            assert!(
                state.failed_load_uri.is_none(),
                "later snapshots must not repeat the failure"
            );
            assert!(!state.loading, "failure {failure} stops the spinner");
            assert!(state.error.is_some(), "failure {failure} reports why");
        }
    }

    #[test]
    fn replacing_a_playing_track_interrupts_queued_audio() {
        let playing = LocalState {
            playback: Playback::Playing,
            ..LocalState::default()
        };
        let stopped = LocalState::default();
        let load = PlayerCommand::Load(LoadSpec::default());

        assert!(command_interrupts_audio(&playing, &PlayerCommand::Next));
        assert!(command_interrupts_audio(&playing, &PlayerCommand::Previous));
        assert!(command_interrupts_audio(&playing, &load));
        assert!(!command_interrupts_audio(&stopped, &PlayerCommand::Next));
        assert!(!command_interrupts_audio(
            &playing,
            &PlayerCommand::Seek(10)
        ));
    }

    /// Spotify making this Connect device inactive must not be mistaken for
    /// the engine session ending. A later playlist load can activate the same
    /// Spirc instance; marking it disconnected makes the UI hold that load
    /// forever while waiting for a reconnect that will never happen.
    #[test]
    fn an_inactive_connect_device_keeps_its_engine_session() {
        let mut state = LocalState {
            connected: true,
            active_client: "Spotifast".into(),
            ..LocalState::default()
        };

        assert!(apply_event(
            &mut state,
            PlayerEvent::SessionDisconnected {
                connection_id: "connection".into(),
                user_name: "listener".into(),
            },
        ));

        assert!(state.connected, "the Spotify session is still usable");
        assert!(state.active_client.is_empty());
    }

    #[tokio::test]
    async fn a_native_load_keeps_its_submission_boundary_when_a_new_command_arrives() {
        let (send, events) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(LocalState {
            submitted_start: Some(11),
            ..Default::default()
        }));
        let (publish, mut snapshots) = tokio::sync::mpsc::unbounded_channel();
        let notify: Notify = Arc::new(move |event| {
            if let EngineEvent::State(snapshot) = event {
                publish.send(snapshot).unwrap()
            }
        });
        let task = tokio::spawn(run_events(
            events,
            Arc::clone(&state),
            notify,
            AudioControl::new(200),
        ));
        send.send(PlayerEvent::PlayRequestIdChanged { play_request_id: 7 })
            .unwrap();
        send.send(PlayerEvent::Loading {
            play_request_id: 7,
            track_id: uri(),
            position_ms: 0,
        })
        .unwrap();
        assert!(snapshots.recv().await.unwrap().loading);
        state.lock().unwrap().submitted_start = Some(12);
        send.send(PlayerEvent::TrackChanged {
            audio_item: Box::new(interlude()),
        })
        .unwrap();
        assert_eq!(
            snapshots.recv().await.unwrap().occurrence_watermark,
            Some(11)
        );
        send.send(PlayerEvent::Unavailable {
            play_request_id: 7,
            track_id: uri(),
        })
        .unwrap();
        let first = snapshots.recv().await.unwrap();
        assert_eq!(first.failure_watermark, Some(11));
        send.send(PlayerEvent::PlayRequestIdChanged { play_request_id: 8 })
            .unwrap();
        send.send(PlayerEvent::AudioKeyUnavailable {
            play_request_id: 8,
            track_id: uri(),
        })
        .unwrap();
        let second = snapshots.recv().await.unwrap();
        assert_eq!(second.failure_watermark, Some(12));
        assert_eq!(first.failed_load_uri, second.failed_load_uri);
        drop(send);
        task.await.unwrap();
    }

    /// Replay the ordered native channel, including a queue edit after the
    /// successor was selected but before its metadata reached the app.
    pub(crate) async fn replay_unavailable_start(
        local_rows: &[String],
        request: u64,
        failed: &str,
        next: &str,
        queued_before: &[&str],
        failed_queue_rows: &[&str],
        queued_after: &[&str],
    ) -> Vec<LocalState> {
        use librespot_playback::player::QueueTrack;
        let queue = |manual: &[&str]| {
            let mut next_tracks: Vec<_> = manual
                .iter()
                .map(|uri| QueueTrack {
                    uri: (*uri).into(),
                    provider: "queue".into(),
                })
                .collect();
            next_tracks.push(QueueTrack {
                uri: next.into(),
                provider: "context".into(),
            });
            PlayerEvent::SetQueue {
                context_uri: "spotify:web-api".into(),
                current_track: None,
                next_tracks,
                prev_tracks: vec![],
            }
        };
        let mut item = interlude();
        item.track_id = SpotifyUri::from_uri(next).unwrap();
        item.uri = next.into();
        let (send, events) = tokio::sync::mpsc::unbounded_channel();
        let (publish, mut reports) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(LocalState {
            connected: true,
            submitted_start: Some(request),
            submitted_first_track: Some(failed.into()),
            ..Default::default()
        }));
        let reader = run_events(
            events,
            Arc::clone(&shared),
            Arc::new(move |event| {
                if let EngineEvent::State(snapshot) = event {
                    publish.send(snapshot).unwrap();
                }
            }),
            AudioControl::new(200),
        );
        shared.lock().unwrap().queue_rows.initialize(local_rows);
        send.send(queue(queued_before)).unwrap();
        let mut id = 0;
        for uri in std::iter::once(failed).chain(failed_queue_rows.iter().copied()) {
            id += 1;
            let track_id = SpotifyUri::from_uri(uri).unwrap();
            send.send(PlayerEvent::PlayRequestIdChanged {
                play_request_id: id,
            })
            .unwrap();
            send.send(PlayerEvent::Loading {
                play_request_id: id,
                track_id: track_id.clone(),
                position_ms: 0,
            })
            .unwrap();
            send.send(PlayerEvent::Unavailable {
                play_request_id: id,
                track_id,
            })
            .unwrap();
        }
        id += 1;
        send.send(PlayerEvent::PlayRequestIdChanged {
            play_request_id: id,
        })
        .unwrap();
        send.send(queue(queued_after)).unwrap();
        send.send(PlayerEvent::TrackChanged {
            audio_item: Box::new(item),
        })
        .unwrap();
        send.send(PlayerEvent::Playing {
            play_request_id: id,
            track_id: SpotifyUri::from_uri(next).unwrap(),
            position_ms: 0,
        })
        .unwrap();
        drop(send);
        reader.await;
        let mut snapshots = vec![];
        while let Some(state) = reports.recv().await {
            snapshots.push(state);
        }
        snapshots
    }

    #[test]
    fn a_playable_collection_start_keeps_the_manual_prefix_for_a_later_preload_failure() {
        let next = |uri: &str| librespot_playback::player::QueueTrack {
            uri: uri.into(),
            provider: "queue".into(),
        };
        for first in ["A", "X"] {
            let mut queue = RecoveryQueue::default();
            queue.replace(&[next("X"), next("B")], &QueueView::default());
            queue.begin_load(
                false,
                Some(CollectionStart {
                    first: Some(first.into()),
                }),
            );
            assert!(queue.started(first).is_none());
            assert_eq!(queue.unavailable("X", false).0, 1);
            assert_eq!(queue.unavailable("X", false).0, 0);
            assert_eq!(queue.unavailable("B", false).0, 1);
        }
        let mut queue = RecoveryQueue::default();
        queue.replace(&[next("X"), next("B")], &QueueView::default());
        queue.begin_load(true, None);
        assert!(queue.started("X").is_none());
        assert_eq!(queue.unavailable("X", false).0, 0);
        assert_eq!(queue.unavailable("B", false).0, 1);
    }

    #[tokio::test]
    async fn an_unread_preload_failure_keeps_its_old_id_and_a_later_failure_gets_the_new_id() {
        use librespot_playback::player::QueueTrack;
        let x = SpotifyUri::from_uri("spotify:track:000000000000000000000X").unwrap();
        let song = uri().to_uri();
        let queue = |has_x| PlayerEvent::SetQueue {
            context_uri: "spotify:web-api".into(),
            current_track: None,
            next_tracks: if has_x {
                vec![QueueTrack {
                    uri: x.to_uri(),
                    provider: "queue".into(),
                }]
            } else {
                vec![]
            },
            prev_tracks: vec![],
        };
        let failure = || PlayerEvent::Unavailable {
            play_request_id: 7,
            track_id: x.clone(),
        };
        let (send, events) = tokio::sync::mpsc::unbounded_channel();
        let (publish, mut reports) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(LocalState {
            connected: true,
            submitted_start: Some(4),
            submitted_first_track: Some(song.into()),
            ..Default::default()
        }));
        let reader = run_events(
            events,
            Arc::clone(&state),
            Arc::new(move |event| {
                if let EngineEvent::State(s) = event {
                    publish.send(s).unwrap();
                }
            }),
            AudioControl::new(200),
        );
        let rows = state.lock().unwrap().queue_rows.clone();
        rows.push(&x.to_uri());
        for event in [
            queue(true),
            PlayerEvent::PlayRequestIdChanged { play_request_id: 7 },
            PlayerEvent::TrackChanged {
                audio_item: Box::new(interlude()),
            },
            PlayerEvent::Playing {
                play_request_id: 7,
                track_id: uri(),
                position_ms: 0,
            },
            failure(),
        ] {
            send.send(event).unwrap();
        }
        rows.rewrite(&[]);
        rows.push(&x.to_uri());
        for event in [queue(false), queue(true), failure()] {
            send.send(event).unwrap();
        }
        drop(send);
        // Even the queue reader runs after the clear and re-add.
        reader.await;
        let mut ids = vec![];
        while let Some(report) = reports.recv().await {
            if report.failed_load_uri.is_some() {
                assert_eq!(report.removed_manual_copies, 1);
                assert_eq!(report.removed_manual_rows.len(), 1);
                ids.push(report.removed_manual_rows[0]);
            }
        }
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(rows.index(ids[0], &x.to_uri()), None);
        assert_eq!(rows.index(ids[1], &x.to_uri()), Some(0));
    }

    #[tokio::test]
    async fn two_native_loads_of_one_song_are_observable_before_either_starts() {
        let (send, events) = tokio::sync::mpsc::unbounded_channel();
        let (publish, mut snapshots) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(run_events(
            events,
            Arc::default(),
            Arc::new(move |event| {
                if let EngineEvent::State(snapshot) = event {
                    publish.send(snapshot).unwrap();
                }
            }),
            AudioControl::new(200),
        ));
        for id in [7, 8] {
            send.send(PlayerEvent::PlayRequestIdChanged {
                play_request_id: id,
            })
            .unwrap();
            send.send(PlayerEvent::Loading {
                play_request_id: id,
                track_id: uri(),
                position_ms: 0,
            })
            .unwrap();
        }
        send.send(PlayerEvent::TrackChanged {
            audio_item: Box::new(interlude()),
        })
        .unwrap();
        drop(send);
        task.await.unwrap();
        for id in [7, 8] {
            let loading = snapshots.recv().await.unwrap();
            assert_eq!(
                loading.native_load,
                Some(NativeLoad {
                    id,
                    loading_uri: Some(uri().to_uri().into())
                })
            );
            assert_eq!(loading.track_sequence, 0);
        }
        let started = snapshots.recv().await.unwrap();
        assert_eq!(started.native_load.unwrap().id, 8);
        assert_eq!(started.track_sequence, 1);
        assert!(snapshots.recv().await.is_none());
    }

    #[test]
    fn a_rejected_audio_key_has_its_own_error() {
        let mut state = LocalState::default();

        assert!(apply_event(
            &mut state,
            PlayerEvent::AudioKeyUnavailable {
                play_request_id: 1,
                track_id: uri(),
            },
        ));
        assert_eq!(state.error.as_deref(), Some(AUDIO_KEY_REFUSED));
        assert!(!state.loading);
    }

    #[test]
    fn repeat_cycles_and_maps() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::Context);
        assert_eq!(RepeatMode::Track.next(), RepeatMode::Off);
        assert_eq!(RepeatMode::from_api("track"), RepeatMode::Track);
        assert_eq!(RepeatMode::Context.api_name(), "context");
    }

    #[test]
    fn device_id_is_stable_hex() {
        let config = EngineConfig {
            buffer_ms: crate::sink::DEFAULT_BUFFER_MS,
            tap: AudioTap::new(),
            eq: crate::eq::shared(),
            device_name: "Spotifast".into(),
            bitrate_kbps: 320,
            normalisation: false,
            autoplay: true,
            gapless: true,
            audio_device: None,
            initial_volume: 1,
            volume_dir: PathBuf::new(),
            audio_cache_dir: None,
            audio_cache_limit: None,
            proxy: crate::settings::ProxyConfig::Off,
            local_files: None,
        };
        let id = config.device_id();
        assert_eq!(id.len(), 40);
        assert_eq!(id, config.device_id());
    }

    #[tokio::test]
    async fn an_old_connect_session_cannot_clear_the_replacement_players_autoplay_track() {
        let song = "spotify:track:recommendation";
        let state = Arc::new(Mutex::new(LocalState {
            autoplay_track: Some(song.into()),
            ..LocalState::default()
        }));
        let (sender, playback) = tokio::sync::watch::channel(None);
        sender.send(Some(PlayerState::default())).unwrap();
        drop(sender);
        watch_autoplay(
            playback,
            Arc::clone(&state),
            Arc::new(|_| panic!("the closed session published a playback update")),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        )
        .await;
        assert_eq!(state.lock().unwrap().autoplay_track.as_deref(), Some(song));
    }

    /// A track that was playing or paused is remembered with its position;
    /// nothing is once playback has stopped.
    #[test]
    fn an_interrupted_track_is_remembered_with_its_position() {
        let mut state = LocalState {
            track: Some(LocalTrack {
                uri: "spotify:track:x".into(),
                duration_ms: 200_000,
                ..LocalTrack::default()
            }),
            playback: Playback::Playing,
            position_ms: 10_000,
            position_at: Some(Instant::now()),
            ..LocalState::default()
        };
        let resume = state.interrupted().expect("playing");
        assert_eq!(resume.uri, "spotify:track:x");
        assert!(resume.playing);
        assert!(resume.position_ms >= 10_000);
        state.playback = Playback::Paused;
        assert!(!state.interrupted().expect("paused").playing);
        state.playback = Playback::Stopped;
        assert!(state.interrupted().is_none());
        state.playback = Playback::Playing;
        state.track = None;
        assert!(state.interrupted().is_none());
    }

    /// The next engine starts at the level set last, exactly.
    #[test]
    fn an_engine_is_heard_at_the_level_set_last() {
        let set_here = 3276;
        assert_eq!(Heard::at(set_here).level(), set_here);
    }
    fn cluster(active: &str, track: &str, playing: bool, volume: u32) -> Cluster {
        let mut cluster = Cluster::new();
        cluster.active_device_id = active.into();
        let state = cluster.player_state.mut_or_insert_default();
        state.track.mut_or_insert_default().uri = track.into();
        state.is_playing = playing;
        let mut device = librespot_protocol::connect::DeviceInfo::new();
        device.volume = volume;
        cluster.device.insert(active.into(), device);
        cluster
    }

    /// A knob turned on the speaker that plays is news; the position
    /// heartbeats Spotify pushes in between are not.
    #[test]
    fn another_devices_volume_is_news_and_its_heartbeat_is_not() {
        let before = cluster("sonos", "spotify:track:a", true, 30_000);
        let shown = ClusterView::of(&before);

        let mut heartbeat = before.clone();
        let state = heartbeat.player_state.mut_or_insert_default();
        state.timestamp = 1_000;
        state.position_as_of_timestamp = 61_000;
        assert!(!shown.changed_elsewhere(&ClusterView::of(&heartbeat), "this"));

        let louder = cluster("sonos", "spotify:track:a", true, 32_000);
        assert!(shown.changed_elsewhere(&ClusterView::of(&louder), "this"));
        assert_eq!(shown.volume_only(&ClusterView::of(&louder)), Some(32_000));
    }

    /// A new volume alone is shown as pushed; with anything else it waits
    /// for the poll, which brings both.
    #[test]
    fn a_volume_alone_is_carried_and_with_more_it_is_polled() {
        let shown = ClusterView::of(&cluster("sonos", "spotify:track:a", true, 30_000));
        for next in [
            cluster("phone", "spotify:track:a", true, 32_000),
            cluster("sonos", "spotify:track:b", true, 32_000),
            cluster("sonos", "spotify:track:a", false, 32_000),
        ] {
            assert_eq!(shown.volume_only(&ClusterView::of(&next)), None);
        }
        let mut gone = cluster("sonos", "spotify:track:a", true, 30_000);
        gone.device.clear();
        assert_eq!(shown.volume_only(&ClusterView::of(&gone)), None);
    }

    #[test]
    fn a_switch_pause_or_new_song_elsewhere_is_news() {
        let shown = ClusterView::of(&cluster("sonos", "spotify:track:a", true, 30_000));
        for next in [
            cluster("phone", "spotify:track:a", true, 30_000),
            cluster("sonos", "spotify:track:a", false, 30_000),
            cluster("sonos", "spotify:track:b", true, 30_000),
        ] {
            assert!(shown.changed_elsewhere(&ClusterView::of(&next), "this"));
        }
        let mut shuffled = cluster("sonos", "spotify:track:a", true, 30_000);
        shuffled
            .player_state
            .mut_or_insert_default()
            .options
            .mut_or_insert_default()
            .shuffling_context = true;
        assert!(shown.changed_elsewhere(&ClusterView::of(&shuffled), "this"));
        // Another collection started at the same song changes Playing from.
        let mut playlist = cluster("sonos", "spotify:track:a", true, 30_000);
        playlist.player_state.mut_or_insert_default().context_uri = "spotify:playlist:b".into();
        assert!(shown.changed_elsewhere(&ClusterView::of(&playlist), "this"));
    }

    /// The first push after connecting is often already a change on another
    /// device, such as a pause on the phone, so it is news and polls.
    #[test]
    fn the_first_push_after_connecting_is_news() {
        let first = ClusterView::of(&cluster("sonos", "spotify:track:a", false, 30_000));
        assert!(ClusterView::default().changed_elsewhere(&first, "this"));
        assert_eq!(ClusterView::default().volume_only(&first), None);
    }

    /// While this device plays, its own events carry every change, so its
    /// pushes ask for no poll. Playback leaving it, or arriving, does.
    #[test]
    fn this_devices_own_playback_is_not_news_but_leaving_it_is() {
        let ours = ClusterView::of(&cluster("this", "spotify:track:a", true, 30_000));
        let next_song = ClusterView::of(&cluster("this", "spotify:track:b", true, 20_000));
        assert!(!ours.changed_elsewhere(&next_song, "this"));

        let elsewhere = ClusterView::of(&cluster("sonos", "spotify:track:b", true, 20_000));
        assert!(ours.changed_elsewhere(&elsewhere, "this"));
        assert!(elsewhere.changed_elsewhere(&ours, "this"));
    }

    /// The log says which of the ways to no lyrics it was, without the words.
    #[test]
    fn a_lyrics_answer_is_described_by_its_shape_and_never_its_words() {
        let (json, outcome) = read_lyrics(b"<html>secret</html>");
        assert!(json.is_none());
        assert_eq!(outcome, "unparseable, 19 bytes");
        assert_eq!(read_lyrics(b"").1, "unparseable, 0 bytes");

        let body = br#"{"lyrics":{"lines":[{"words":"secret"},{"words":"words"}]}}"#;
        let (json, outcome) = read_lyrics(body);
        assert!(json.is_some());
        assert_eq!(outcome, "found, 2 lines");

        let (json, outcome) = read_lyrics(b"{\"message\":\"secret\"}");
        assert!(json.is_some(), "a body the caller still gets to read");
        assert_eq!(outcome, "no lines in the answer, 20 bytes");
    }

    /// The official client's request, cover included; librespot adds its
    /// `product`, `country` and `salt` after an `&`.
    #[test]
    fn the_lyrics_request_names_the_album_cover() {
        let id = SpotifyId::from_base62("4uLU6hMCjMI75M1A2tKUQC").unwrap();
        let cover = FileId::from_raw(&[0xab; 20]);
        assert_eq!(
            lyrics_endpoint(&id, Some(&cover)),
            format!(
                "/color-lyrics/v2/track/4uLU6hMCjMI75M1A2tKUQC/image/spotify:image:{}\
                 ?format=json&vocalRemoval=false&market=from_token",
                "ab".repeat(20)
            )
        );
        assert_eq!(
            lyrics_endpoint(&id, None),
            "/color-lyrics/v2/track/4uLU6hMCjMI75M1A2tKUQC\
             ?format=json&vocalRemoval=false&market=from_token"
        );
    }
}
