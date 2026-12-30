//! Windows System Media Transport Controls (GlobalSystemMediaTransportControlsSessionManager).
//!
//! A dedicated MTA thread owns every WinRT object. Once per second it enumerates *all* media
//! sessions (`GetSessions()`), picks the one to show, emits `media:state` when anything changes,
//! and executes transport commands sent over a channel.
//!
//! Playing sessions win. Prefer Liner within a playback state, then Windows' current session.
//!
//! Liner is Electron/Chromium, which needs three kinds of resilience (see `win32/liner.rs`):
//! * metadata goes transiently empty during crossfades -> fall back to the player's window title,
//!   then to the last valid metadata, and keep the previous cover until the new one arrives;
//! * transport commands the renderer does not acknowledge within 250 ms (or reports as
//!   unsupported) are re-sent as hardware media keys through `SendInput`;
//! * a player with no SMTC session at all is still shown from its window title.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use once_cell::sync::OnceCell;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionMediaProperties as MediaProperties,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Storage::Streams::{DataReader, InputStreamOptions};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
};

use super::liner;

/// How long Liner's renderer gets to acknowledge a transport command before media keys are sent.
const ACK_TIMEOUT: Duration = Duration::from_millis(250);
const ACK_POLL: Duration = Duration::from_millis(25);
/// How long the previous metadata / cover stay on screen while a crossfade reports nothing.
const CROSSFADE_HOLD: Duration = Duration::from_secs(6);
/// Chromium may publish the new title before the new cover: keep re-reading for this long.
const COVER_REFRESH: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCommand {
    TogglePlayPause,
    Pause,
    Play,
    Next,
    Previous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    Playing,
    Paused,
    Stopped,
    Closed,
    Opened,
    Changing,
    #[default]
    Unknown,
}

impl Status {
    fn from_winrt(status: PlaybackStatus) -> Status {
        match status {
            PlaybackStatus::Playing => Status::Playing,
            PlaybackStatus::Paused => Status::Paused,
            PlaybackStatus::Stopped => Status::Stopped,
            PlaybackStatus::Closed => Status::Closed,
            PlaybackStatus::Opened => Status::Opened,
            PlaybackStatus::Changing => Status::Changing,
            _ => Status::Unknown,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Status::Playing => "Playing",
            Status::Paused => "Paused",
            Status::Stopped => "Stopped",
            Status::Closed => "Closed",
            Status::Opened => "Opened",
            Status::Changing => "Changing",
            Status::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MediaState {
    pub available: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// "Playing" | "Paused" | "Stopped" | "Closed" | "Opened" | "Changing" | "Unknown"
    pub status: String,
    pub source_app: String,
    /// The source is the Liner desktop player (drives the badge and artwork click).
    pub is_liner: bool,
    pub thumbnail: Option<std::sync::Arc<str>>,
    pub can_next: bool,
    pub can_previous: bool,
    /// Seek bar: track length and position at `position_at` (Unix ms); 0 when the player reports no timeline.
    pub duration_ms: i64,
    pub position_ms: i64,
    pub position_at: i64,
    pub can_seek: bool,
}

impl MediaState {
    fn changed(&self, previous: &Self) -> bool {
        // The seek bar extrapolates playback between timeline updates. Still report seeks.
        let elapsed = if self.status == "Playing" {
            self.position_at.saturating_sub(previous.position_at).max(0)
        } else { 0 };
        let expected = previous.position_ms.saturating_add(elapsed).min(self.duration_ms);
        if self.position_ms.abs_diff(expected) > if self.status == "Playing" { 1200 } else { 0 } {
            return true;
        }
        let mut comparable = previous.clone();
        comparable.position_ms = self.position_ms;
        comparable.position_at = self.position_at;
        self != &comparable
    }
}

struct Request {
    command: MediaCommand,
    reply: Sender<Result<(), String>>,
}

enum WorkerMsg {
    Command(Request),
    Wake,
}

static SENDER: OnceCell<parking_lot::Mutex<Sender<WorkerMsg>>> = OnceCell::new();
static LATEST: OnceCell<parking_lot::Mutex<MediaState>> = OnceCell::new();

pub fn latest() -> MediaState {
    LATEST.get().map(|m| m.lock().clone()).unwrap_or_default()
}

/// Wake the SMTC poller immediately (e.g. when an auto-hidden dock reveals).
pub fn wake() {
    if let Some(sender) = SENDER.get() {
        let _ = sender.lock().send(WorkerMsg::Wake);
    }
}

pub fn send(command: MediaCommand) -> Result<(), String> {
    let sender = SENDER.get().ok_or("media service not running")?.lock().clone();
    let (tx, rx) = mpsc::channel();
    sender.send(WorkerMsg::Command(Request { command, reply: tx })).map_err(|e| e.to_string())?;
    rx.recv_timeout(Duration::from_secs(5)).map_err(|_| "media command timed out".to_string())?
}

// ---------------------------------------------------------------------------------------------
// Pure decision logic (unit tested)
// ---------------------------------------------------------------------------------------------

/// Lower is better. A paused player must never eclipse a playing one.
pub fn session_rank(aumid: &str, status: Status) -> u8 {
    match (liner::is_liner_aumid(aumid), status) {
        (true, Status::Playing) => 0,
        (false, Status::Playing) => 1,
        (true, Status::Paused) => 2,
        (false, Status::Paused) => 3,
        (true, _) => 4,
        (false, _) => 5,
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub aumid: String,
    pub status: Status,
    /// This is the session Windows itself reports as current (tie-breaker within a rank).
    pub is_current: bool,
}

/// Index of the session to present, or `None` when there are no sessions.
pub fn pick_session(candidates: &[Candidate]) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .min_by_key(|(index, c)| (session_rank(&c.aumid, c.status), !c.is_current, *index))
        .map(|(index, _)| index)
}

/// What can be observed about a session before / after a transport command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    pub status: Status,
    pub track: String,
    pub position: i64,
    pub updated: i64,
}

/// Did the player visibly react to `command`?
pub fn acknowledged(command: MediaCommand, before: &Observed, after: &Observed) -> bool {
    match command {
        MediaCommand::TogglePlayPause => after.status != before.status,
        MediaCommand::Pause => after.status != Status::Playing,
        MediaCommand::Play => after.status == Status::Playing,
        MediaCommand::Next | MediaCommand::Previous => after != before,
    }
}

/// Should the hardware media key be dispatched as a fallback?
///
/// `capable`: the session advertises the control. `accepted`: `Try…Async` returned true.
/// `acked`: the state change was observed within the timeout. `status`: playback status now.
/// The play/pause key is a toggle, so it is only sent when it moves towards the requested state.
pub fn needs_media_key(command: MediaCommand, capable: bool, accepted: bool, acked: bool, status: Status) -> bool {
    if capable && accepted && acked {
        return false;
    }
    match command {
        MediaCommand::Pause => status == Status::Playing,
        MediaCommand::Play => status != Status::Playing,
        MediaCommand::TogglePlayPause | MediaCommand::Next | MediaCommand::Previous => true,
    }
}

pub fn media_key_for(command: MediaCommand) -> VIRTUAL_KEY {
    match command {
        MediaCommand::TogglePlayPause | MediaCommand::Pause | MediaCommand::Play => VK_MEDIA_PLAY_PAUSE,
        MediaCommand::Next => VK_MEDIA_NEXT_TRACK,
        MediaCommand::Previous => VK_MEDIA_PREV_TRACK,
    }
}

/// Metadata to show for a Liner session: the session's own when it has a title, else the window
/// title, else the last valid metadata while it is still fresh.
pub fn resolve_metadata(
    session: (&str, &str, &str),
    window: Option<(String, String)>,
    held: Option<(&str, &str, &str)>,
) -> (String, String, String) {
    let (title, artist, album) = session;
    if !title.trim().is_empty() {
        return (title.to_string(), artist.to_string(), album.to_string());
    }
    if let Some((track, window_artist)) = window {
        let artist = if window_artist.is_empty() { artist.to_string() } else { window_artist };
        return (track, artist, album.to_string());
    }
    match held {
        Some((t, a, al)) => (t.to_string(), a.to_string(), al.to_string()),
        None => (String::new(), artist.to_string(), album.to_string()),
    }
}

// ---------------------------------------------------------------------------------------------
// WinRT plumbing
// ---------------------------------------------------------------------------------------------

fn send_media_key(key: VIRTUAL_KEY) -> Result<(), String> {
    let input = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: key, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    };
    let inputs = [input(KEYEVENTF_EXTENDEDKEY), input(KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP)];
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize == inputs.len() { Ok(()) } else { Err("the media key could not be sent".into()) }
}

fn session_status(session: &GlobalSystemMediaTransportControlsSession) -> Status {
    session
        .GetPlaybackInfo()
        .and_then(|info| info.PlaybackStatus())
        .map(Status::from_winrt)
        .unwrap_or_default()
}

fn session_aumid(session: &GlobalSystemMediaTransportControlsSession) -> String {
    session.SourceAppUserModelId().map(|s| s.to_string()).unwrap_or_default()
}

fn observe(session: &GlobalSystemMediaTransportControlsSession) -> Observed {
    let track = session
        .TryGetMediaPropertiesAsync()
        .and_then(|op| op.join())
        .map(|p| format!("{}|{}", p.Title().map(|s| s.to_string()).unwrap_or_default(), p.Artist().map(|s| s.to_string()).unwrap_or_default()))
        .unwrap_or_default();
    let timeline = session.GetTimelineProperties().ok();
    Observed {
        status: session_status(session),
        track,
        position: timeline.as_ref().and_then(|t| t.Position().ok()).map(|p| p.Duration).unwrap_or(0),
        updated: timeline.as_ref().and_then(|t| t.LastUpdatedTime().ok()).map(|t| t.UniversalTime).unwrap_or(0),
    }
}

/// Every session plus the index of the one to present.
fn choose_session(manager: &GlobalSystemMediaTransportControlsSessionManager) -> Option<(GlobalSystemMediaTransportControlsSession, String, bool)> {
    let current = manager.GetCurrentSession().ok();
    let mut sessions: Vec<GlobalSystemMediaTransportControlsSession> = Vec::new();
    if let Ok(list) = manager.GetSessions() {
        let count = list.Size().unwrap_or(0);
        for i in 0..count {
            if let Ok(session) = list.GetAt(i) {
                sessions.push(session);
            }
        }
    }
    // GetSessions can momentarily lag behind GetCurrentSession; never lose the current one.
    let current_id = current.as_ref().map(session_aumid);
    if let Some(s) = &current {
        if !sessions.iter().any(|other| other == s || Some(session_aumid(other)) == current_id) {
            sessions.push(s.clone());
        }
    }
    let exact = current.as_ref().is_some_and(|s| sessions.contains(s));
    let candidates: Vec<Candidate> = sessions
        .iter()
        .map(|s| {
            let aumid = session_aumid(s);
            let is_current = if exact { current.as_ref() == Some(s) } else { current_id.as_deref() == Some(&aumid) };
            Candidate { status: session_status(s), is_current, aumid }
        })
        .collect();
    let index = pick_session(&candidates)?;
    let aumid = candidates[index].aumid.clone();
    let only_session = sessions.len() == 1;
    Some((sessions.swap_remove(index), aumid, only_session))
}

fn read_thumbnail(props: &MediaProperties) -> Option<String> {
    let reference = props.Thumbnail().ok()?;
    let stream = reference.OpenReadAsync().ok()?.join().ok()?;
    let content_type = stream.ContentType().map(|c| c.to_string()).unwrap_or_default();
    let size = stream.Size().unwrap_or(0);
    if size > MAX_COVER_BYTES as u64 {
        return None;
    }
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    // DataReader can short-read even a sized stream. Never cache an incomplete image.
    let mut bytes = Vec::new();
    reader.SetInputStreamOptions(InputStreamOptions::Partial).ok()?;
    loop {
        let remaining = (if size == 0 { MAX_COVER_BYTES + 1 } else { size as usize }) - bytes.len();
        if remaining == 0 { break; }
        let n = reader.LoadAsync(remaining.min(64 * 1024) as u32).ok()?.join().ok()? as usize;
        if n == 0 {
            if size != 0 { return None; }
            break;
        }
        let start = bytes.len();
        if start + n > MAX_COVER_BYTES { return None; }
        bytes.resize(start + n, 0);
        reader.ReadBytes(&mut bytes[start..]).ok()?;
    }
    if bytes.is_empty() {
        return None;
    }
    // Downscale huge covers (>20 KB & >160 px) so 2-8 MB album art never bloats WebView2 RAM or JSON IPC.
    if bytes.len() > 20 * 1024 {
        if let Ok(img) = image::load_from_memory(&bytes) {
            if img.width() > 160 || img.height() > 160 {
                let small = img.thumbnail(160, 160);
                let mut png = Vec::new();
                if small.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).is_ok() && png.len() < bytes.len() {
                    return Some(format!("data:image/png;base64,{}", STANDARD.encode(png)));
                }
            }
        }
    }
    // Unknown bytes keep the old default: WebView2 sniffs the real type of an <img> data URL anyway.
    let mime = image_mime(&bytes)
        .map(str::to_string)
        .or_else(|| content_type.starts_with("image/").then_some(content_type))
        .unwrap_or_else(|| "image/png".to_string());
    Some(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

/// Largest cover read from a media session.
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;

/// Image type from the first bytes: players often leave the stream's content type empty or wrong.
pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        [b'B', b'M', ..] => Some("image/bmp"),
        _ => None,
    }
}

struct Cover {
    source: String,
    key: String,
    data: Option<std::sync::Arc<str>>,
    /// Retry missing or outgoing art quickly during a track change.
    refresh_until: Instant,
    retry_at: Instant,
    /// Post-refresh misses: cap infinite 3 s retries for tracks that simply have no cover art.
    misses: u8,
    /// Previous track's cover, shown until the new one arrives or the hold expires.
    carried: Option<(std::sync::Arc<str>, Instant)>,
}

struct HeldMetadata {
    source: String,
    title: String,
    artist: String,
    album: String,
    at: Instant,
}

/// Some browser sessions keep sending Paused/Changing while their actual timeline advances.
/// Require two consecutive clock-like steps or matching audio samples on one track.
/// A seek alone never starts the animation.
#[derive(Default)]
struct Progress {
    track: (String, String, String),
    position: i64,
    updated: i64,
    steps: u8,
}

impl Progress {
    fn observe(&mut self, state: &mut MediaState, audible: bool) {
        let track = (state.source_app.clone(), state.title.clone(), state.artist.clone());
        let elapsed = state.position_at.saturating_sub(self.updated);
        let delta = state.position_ms - self.position;
        let timeline = (250..=5000).contains(&elapsed) && delta >= elapsed / 2 && delta <= elapsed * 2;
        let moving = track == self.track && (timeline || audible);
        if !matches!(state.status.as_str(), "Paused" | "Opened" | "Changing" | "Unknown") || !moving {
            self.steps = 0;
        } else {
            self.steps = self.steps.saturating_add(1);
            if self.steps >= 2 {
                state.status = Status::Playing.name().into();
            }
        }
        self.track = track;
        self.position = state.position_ms;
        self.updated = state.position_at;
    }
}

#[derive(Default)]
struct Poller {
    progress: Progress,
    cover: Option<Cover>,
    held: Option<HeldMetadata>,
    idle_polls: u32,
    windowed: Option<MediaState>,
    /// Cached WinRT media properties for an unchanged paused/stopped session so we skip
    /// cross-process `TryGetMediaPropertiesAsync` RPC every second when nothing changed.
    cached_sig: Option<(String, String, i64, i64)>,
    cached_meta: (String, String, String),
    cached_meta_at: Option<Instant>,
}

impl Poller {
    /// A running Liner that exposes no media session at all: show what its window title says.
    fn window_only_state(&mut self) -> MediaState {
        // Enumerating processes every few seconds when Liner isn't installed burns CPU: poll every 15 ticks.
        self.idle_polls = self.idle_polls.wrapping_add(1);
        if self.idle_polls % 15 == 1 {
            self.windowed = liner::window_metadata().filter(|(_, artist)| !artist.is_empty()).map(|(title, artist)| MediaState {
                available: true,
                title,
                artist,
                status: Status::Unknown.name().to_string(),
                source_app: "Liner.exe".into(),
                is_liner: true,
                can_next: true,
                can_previous: true,
                ..Default::default()
            });
        }
        self.windowed.clone().unwrap_or_default()
    }

    fn cover_for(&mut self, props: Option<&MediaProperties>, state: &MediaState) -> Option<std::sync::Arc<str>> {
        let now = Instant::now();
        let key = format!("{}|{}|{}|{}", state.source_app, state.title, state.artist, state.album);
        let same_track = self.cover.as_ref().is_some_and(|c| c.key == key);
        if !same_track {
            let previous = self.cover.take();
            // Crossfade: keep the outgoing cover on screen until the incoming one is published.
            let carried = previous
                .filter(|p| state.is_liner && p.source == state.source_app)
                .and_then(|p| p.data.or(p.carried.filter(|(_, until)| *until > now).map(|(data, _)| data)))
                .map(|data| (data, now + CROSSFADE_HOLD));
            self.cover = Some(Cover { source: state.source_app.clone(), key, data: None, refresh_until: now + COVER_REFRESH, retry_at: now, misses: 0, carried });
        }
        let cover = self.cover.as_mut()?;
        if cover.data.is_none() && now >= cover.retry_at && cover.misses < 4 {
            cover.retry_at = now + Duration::from_secs(if now < cover.refresh_until { 1 } else { 3 });
            if let Some(fresh) = props.and_then(read_thumbnail) {
                // A cover identical to the carried one is the outgoing track's: not "arrived" yet.
                let stale = cover.carried.as_ref().is_some_and(|(old, _)| old.as_ref() == fresh) && now < cover.refresh_until;
                if !stale {
                    cover.data = Some(fresh.into());
                    cover.carried = None;
                    cover.misses = 0;
                }
            } else if now >= cover.refresh_until {
                cover.misses = cover.misses.saturating_add(1);
            }
        }
        cover.data.clone().or_else(|| cover.carried.as_ref().filter(|(_, until)| *until > now).map(|(data, _)| data.clone()))
    }

    fn snapshot(&mut self, manager: &GlobalSystemMediaTransportControlsSessionManager, hidden: bool) -> MediaState {
        let Some((session, aumid, only_session)) = choose_session(manager) else {
            self.cover = None;
            self.cached_sig = None;
            self.cached_meta_at = None;
            self.progress = Progress::default();
            return self.window_only_state();
        };
        self.idle_polls = 0;
        self.windowed = None;

        let mut state = MediaState { available: true, status: Status::Unknown.name().into(), is_liner: liner::is_liner_aumid(&aumid), source_app: aumid, ..Default::default() };
        if let Ok(info) = session.GetPlaybackInfo() {
            if let Ok(status) = info.PlaybackStatus() {
                state.status = Status::from_winrt(status).name().to_string();
            }
            if let Ok(controls) = info.Controls() {
                state.can_next = controls.IsNextEnabled().unwrap_or(false);
                state.can_previous = controls.IsPreviousEnabled().unwrap_or(false);
                state.can_seek = controls.IsPlaybackPositionEnabled().unwrap_or(false);
            }
        }
        if let Ok(timeline) = session.GetTimelineProperties() {
            let start = timeline.StartTime().map(|t| t.Duration).unwrap_or(0);
            let end = timeline.EndTime().map(|t| t.Duration).unwrap_or(0);
            let position = timeline.Position().map(|t| t.Duration).unwrap_or(0);
            state.duration_ms = ((end - start) / 10_000).max(0);
            state.position_ms = ((position - start) / 10_000).clamp(0, state.duration_ms);
            state.position_at = timeline.LastUpdatedTime().map(|t| unix_ms(t.UniversalTime)).unwrap_or(0);
        }
        state.can_seek &= state.duration_ms > 0;

        let meta_dirty = META_DIRTY.swap(false, std::sync::atomic::Ordering::AcqRel);
        let sig = (state.source_app.clone(), state.status.clone(), state.position_ms, state.position_at);
        let cache_ttl = if hidden { Duration::from_secs(30) } else { Duration::from_secs(10) };
        let cover_settled = self.cover.as_ref().is_some_and(|c| c.data.is_some() || c.misses >= 4);
        let reuse_props = !meta_dirty
            && state.status != "Playing"
            && cover_settled
            && self.cached_sig.as_ref() == Some(&sig)
            && self.cached_meta_at.is_some_and(|t| t.elapsed() < cache_ttl);

        let props = if reuse_props {
            state.title = self.cached_meta.0.clone();
            state.artist = self.cached_meta.1.clone();
            state.album = self.cached_meta.2.clone();
            None
        } else {
            let p = session.TryGetMediaPropertiesAsync().and_then(|op| op.join()).ok();
            if let Some(props) = &p {
                state.title = props.Title().map(|s| s.to_string()).unwrap_or_default();
                state.artist = props.Artist().map(|s| s.to_string()).unwrap_or_default();
                state.album = props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default();
                self.cached_sig = Some(sig);
                self.cached_meta = (state.title.clone(), state.artist.clone(), state.album.clone());
                self.cached_meta_at = Some(Instant::now());
            }
            p
        };

        if state.is_liner {
            // Media keys reach Liner even when its session does not advertise the controls.
            state.can_next = true;
            state.can_previous = true;
            if state.title.trim().is_empty() {
                let now = Instant::now();
                let held = self
                    .held
                    .as_ref()
                    .filter(|h| h.source == state.source_app && now.duration_since(h.at) < CROSSFADE_HOLD)
                    .map(|h| (h.title.as_str(), h.artist.as_str(), h.album.as_str()));
                let (title, artist, album) =
                    resolve_metadata((&state.title, &state.artist, &state.album), liner::window_metadata(), held);
                state.title = title;
                state.artist = artist;
                state.album = album;
            } else {
                self.held = Some(HeldMetadata {
                    source: state.source_app.clone(),
                    title: state.title.clone(),
                    artist: state.artist.clone(),
                    album: state.album.clone(),
                    at: Instant::now(),
                });
            }
        }

        // A browser mixes tabs into one process. Never attribute that audio to a paused PWA
        // when there are competing sessions, or infer playback from the default endpoint.
        let audible = !hidden
            && only_session
            && !state.title.is_empty()
            && matches!(state.status.as_str(), "Paused" | "Unknown" | "Changing" | "Opened")
            && super::audio::player_audible(&state.source_app);
        self.progress.observe(&mut state, audible);
        state.thumbnail = self.cover_for(props.as_ref(), &state);
        state
    }
}

/// WinRT `DateTime` (100 ns ticks since 1601) -> Unix milliseconds.
fn unix_ms(universal_time: i64) -> i64 {
    (universal_time - 116_444_736_000_000_000) / 10_000
}

/// Seek bar click: move the presented session to `position_ms`.
pub fn seek(position_ms: i64) -> Result<(), String> {
    let _com = crate::win32::ComApartment::mta();
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|op| op.join()).map_err(|e| e.to_string())?;
    let (session, _, _) = choose_session(&manager).ok_or("nothing is playing")?;
    let start = session.GetTimelineProperties().and_then(|t| t.StartTime()).map(|t| t.Duration).unwrap_or(0);
    let accepted = session
        .TryChangePlaybackPositionAsync(start + position_ms.max(0) * 10_000)
        .and_then(|op| op.join())
        .map_err(|e| e.to_string())?;
    if accepted {
        wake();
        Ok(())
    } else {
        Err("the media app does not support seeking".into())
    }
}

fn execute(manager: &GlobalSystemMediaTransportControlsSessionManager, command: MediaCommand) -> Result<(), String> {
    let Some((session, aumid, _)) = choose_session(manager) else {
        // No session: a running Liner still answers hardware media keys.
        if liner::windows().is_empty() {
            return Err("nothing is playing".into());
        }
        return send_media_key(media_key_for(command));
    };
    let is_liner = liner::is_liner_aumid(&aumid);
    let controls = session.GetPlaybackInfo().and_then(|info| info.Controls()).ok();
    let capable = controls
        .as_ref()
        .and_then(|c| match command {
            MediaCommand::TogglePlayPause => c.IsPlayPauseToggleEnabled(),
            MediaCommand::Pause => c.IsPauseEnabled(),
            MediaCommand::Play => c.IsPlayEnabled(),
            MediaCommand::Next => c.IsNextEnabled(),
            MediaCommand::Previous => c.IsPreviousEnabled(),
        }
        .ok())
        .unwrap_or(true);

    let before = if is_liner { observe(&session) } else { Observed::default() };
    // A capability reported as false is still attempted for other players (their flags are often
    // wrong); for Liner the media key is the more reliable path, so skip straight to it.
    let attempt = !is_liner || capable;
    let accepted = attempt
        && match command {
            MediaCommand::TogglePlayPause => session.TryTogglePlayPauseAsync(),
            MediaCommand::Pause => session.TryPauseAsync(),
            MediaCommand::Play => session.TryPlayAsync(),
            MediaCommand::Next => session.TrySkipNextAsync(),
            MediaCommand::Previous => session.TrySkipPreviousAsync(),
        }
        .and_then(|op| op.join())
        .unwrap_or(false);

    if !is_liner {
        if accepted {
            return Ok(());
        }
        // Some players (Chromium / Electron) report Play & Pause separately while rejecting TogglePlayPause.
        if matches!(command, MediaCommand::TogglePlayPause) {
            let playing = session
                .GetPlaybackInfo()
                .and_then(|i| i.PlaybackStatus())
                .map(|s| s == PlaybackStatus::Playing)
                .unwrap_or(false);
            let fallback = if playing { session.TryPauseAsync() } else { session.TryPlayAsync() }
                .and_then(|op| op.join())
                .unwrap_or(false);
            if fallback {
                return Ok(());
            }
        }
        return Err("the media app rejected the command".into());
    }

    let mut after = before.clone();
    let mut acked = false;
    if accepted {
        let deadline = Instant::now() + ACK_TIMEOUT;
        loop {
            after = observe(&session);
            acked = acknowledged(command, &before, &after);
            if acked || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(ACK_POLL);
        }
    }
    if needs_media_key(command, capable, accepted, acked, after.status) {
        send_media_key(media_key_for(command))?;
    }
    Ok(())
}

fn waves_enabled(s: &crate::storage::settings::Settings, media: &MediaState, main_visible: bool, extra_visible: bool) -> bool {
    let visible = main_visible || (s.dock_all_monitors && extra_visible);
    visible && s.music_ambiance && s.glass_bulge && !s.eco_mode && s.uses_glass_capture()
        && media.available && media.status == "Playing"
}

pub(super) fn wave_source(app: &AppHandle) -> Option<String> {
    let app_state = app.state::<crate::AppState>();
    let settings = app_state.settings.read();
    let media = LATEST.get()?.lock();
    waves_enabled(&settings, &media, !super::window_manager::main_dock_hidden(), super::window_manager::extra_dock_visible())
        .then(|| media.source_app.clone())
}

/// Lock-free playback flag for 1 Hz `screen_time` idle checks (avoids locking `LATEST`).
static IS_PLAYING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Invalidates the paused-session metadata cache when SMTC notifies a track/session change or transport command.
static META_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Triggers re-attaching playback listeners across all SMTC sessions when the session list changes.
static SESSIONS_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn is_playing() -> bool {
    IS_PLAYING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Event subscription handle for the currently tracked SMTC session.
struct SessionWatch {
    session: GlobalSystemMediaTransportControlsSession,
    aumid: String,
    playback_tok: Option<i64>,
    media_tok: Option<i64>,
    timeline_tok: Option<i64>,
}

impl SessionWatch {
    fn attach(session: GlobalSystemMediaTransportControlsSession, aumid: String) -> Self {
        use windows::Foundation::TypedEventHandler;
        let playback_tok = session
            .PlaybackInfoChanged(&TypedEventHandler::new(|_, _| {
                wake();
                Ok(())
            }))
            .ok();
        let media_tok = session
            .MediaPropertiesChanged(&TypedEventHandler::new(|_, _| {
                META_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                wake();
                Ok(())
            }))
            .ok();
        let timeline_tok = session
            .TimelinePropertiesChanged(&TypedEventHandler::new(|_, _| {
                wake();
                Ok(())
            }))
            .ok();
        Self { session, aumid, playback_tok, media_tok, timeline_tok }
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) {
        if let Some(t) = self.playback_tok.take() {
            let _ = self.session.RemovePlaybackInfoChanged(t);
        }
        if let Some(t) = self.media_tok.take() {
            let _ = self.session.RemoveMediaPropertiesChanged(t);
        }
        if let Some(t) = self.timeline_tok.take() {
            let _ = self.session.RemoveTimelinePropertiesChanged(t);
        }
    }
}

/// Lightweight playback-only watch for non-selected SMTC sessions so resuming another player
/// (e.g. Spotify while a browser tab is paused) wakes the poller immediately.
struct OtherSessionWatch {
    session: GlobalSystemMediaTransportControlsSession,
    playback_tok: Option<i64>,
}

impl OtherSessionWatch {
    fn attach(session: GlobalSystemMediaTransportControlsSession) -> Self {
        use windows::Foundation::TypedEventHandler;
        let playback_tok = session
            .PlaybackInfoChanged(&TypedEventHandler::new(|_, _| {
                META_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                wake();
                Ok(())
            }))
            .ok();
        Self { session, playback_tok }
    }
}

impl Drop for OtherSessionWatch {
    fn drop(&mut self) {
        if let Some(t) = self.playback_tok.take() {
            let _ = self.session.RemovePlaybackInfoChanged(t);
        }
    }
}

fn emit_media_state(app: &AppHandle, payload: &MediaEvent<'_>) {
    // Deliver to main dock, visible extra docks, floating mini-player, and open Settings (Music Ambiance preview).
    super::window_manager::emit_to_docks(app, "media:state", payload.clone());
    if app.get_webview_window("mini-player").is_some() {
        let _ = app.emit_to("mini-player", "media:state", payload.clone());
    }
    if app.get_webview_window("settings").is_some() {
        let _ = app.emit_to("settings", "media:state", payload.clone());
    }
}

fn run(app: AppHandle, rx: Receiver<WorkerMsg>) {
    use windows::Foundation::TypedEventHandler;
    let _com = crate::win32::ComApartment::mta();
    let mut manager: Option<GlobalSystemMediaTransportControlsSessionManager> = None;
    let mut mgr_t1: Option<i64> = None;
    let mut mgr_t2: Option<i64> = None;
    let mut session_watch: Option<SessionWatch> = None;
    let mut other_watches: Vec<OtherSessionWatch> = Vec::new();
    let mut last_sent: Option<MediaState> = None;
    let mut poller = Poller::default();
    let mut follow_up_wake: Option<Instant> = None;
    let mut playing_ticks: u32 = 0;
    loop {
        if manager.is_none() {
            manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|op| op.join()).ok();
            if let Some(m) = &manager {
                mgr_t1 = m
                    .SessionsChanged(&TypedEventHandler::new(|_, _| {
                        META_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                        SESSIONS_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                        wake();
                        Ok(())
                    }))
                    .ok();
                mgr_t2 = m
                    .CurrentSessionChanged(&TypedEventHandler::new(|_, _| {
                        META_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                        SESSIONS_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                        wake();
                        Ok(())
                    }))
                    .ok();
                SESSIONS_DIRTY.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let awake = super::sentinel::display_on() && !super::sentinel::session_locked();
        let hidden = !awake || (super::window_manager::main_dock_hidden() && !super::window_manager::extra_dock_visible());
        let currently_playing = IS_PLAYING.load(std::sync::atomic::Ordering::Relaxed);
        // Native WinRT SMTC events wake us instantaneously; fallback polling only catches stale
        // Chromium timelines (5 s while playing & visible, 30 s while paused/hidden, 60 s locked/off).
        let base_timeout = if !awake {
            Duration::from_secs(60)
        } else if hidden || !currently_playing {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(5)
        };
        let timeout = match follow_up_wake {
            Some(at) => at.saturating_duration_since(Instant::now()).min(base_timeout),
            None => base_timeout,
        };
        match rx.recv_timeout(timeout) {
            Ok(WorkerMsg::Command(request)) => {
                let result = match &manager {
                    Some(m) => execute(m, request.command),
                    None => Err("media service unavailable".into()),
                };
                if result.is_ok() {
                    META_DIRTY.store(true, std::sync::atomic::Ordering::Release);
                    follow_up_wake = Some(Instant::now() + Duration::from_millis(160));
                }
                let _ = request.reply.send(result);
            }
            Ok(WorkerMsg::Wake) => {}
            Err(RecvTimeoutError::Timeout) => {
                if follow_up_wake.is_some_and(|at| Instant::now() >= at) {
                    follow_up_wake = None;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                drop(session_watch);
                other_watches.clear();
                if let Some(m) = &manager {
                    if let Some(a) = mgr_t1.take() {
                        let _ = m.RemoveSessionsChanged(a);
                    }
                    if let Some(b) = mgr_t2.take() {
                        let _ = m.RemoveCurrentSessionChanged(b);
                    }
                }
                return;
            }
        }
        let awake = super::sentinel::display_on() && !super::sentinel::session_locked();
        if !awake {
            continue;
        }
        let hidden = super::window_manager::main_dock_hidden() && !super::window_manager::extra_dock_visible();
        // Recover cleanly if the Windows Shell SMTC host restarted and invalidated our COM proxy.
        let mgr_dead = manager
            .as_ref()
            .is_some_and(|m| m.GetSessions().is_err() && m.GetCurrentSession().is_err());
        if mgr_dead {
            session_watch = None;
            other_watches.clear();
            if let Some(m) = manager.take() {
                if let Some(a) = mgr_t1.take() {
                    let _ = m.RemoveSessionsChanged(a);
                }
                if let Some(b) = mgr_t2.take() {
                    let _ = m.RemoveCurrentSessionChanged(b);
                }
            }
            SESSIONS_DIRTY.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Some(m) = &manager {
            let mut primary_changed = false;
            match choose_session(m) {
                Some((sess, aumid, _)) => {
                    let same = session_watch.as_ref().is_some_and(|w| w.aumid == aumid && w.session == sess);
                    if !same {
                        session_watch = Some(SessionWatch::attach(sess, aumid));
                        primary_changed = true;
                    }
                }
                None => {
                    if session_watch.is_some() {
                        session_watch = None;
                        primary_changed = true;
                    }
                }
            }
            if primary_changed || SESSIONS_DIRTY.swap(false, std::sync::atomic::Ordering::AcqRel) {
                other_watches.clear();
                if let Ok(list) = m.GetSessions() {
                    let count = list.Size().unwrap_or(0);
                    for i in 0..count {
                        if let Ok(sess) = list.GetAt(i) {
                            let is_primary = session_watch.as_ref().is_some_and(|w| w.session == sess);
                            if !is_primary {
                                other_watches.push(OtherSessionWatch::attach(sess));
                            }
                        }
                    }
                }
            }
        }
        let state = match &manager {
            Some(m) => poller.snapshot(m, hidden),
            None => MediaState::default(),
        };
        let playing = state.status == "Playing";
        IS_PLAYING.store(playing, std::sync::atomic::Ordering::Relaxed);
        let was_playing = last_sent.as_ref().is_some_and(|prev| prev.status == "Playing");
        if let Some(latest) = LATEST.get() {
            *latest.lock() = state.clone();
        }
        if last_sent.as_ref().is_none_or(|prev| state.changed(prev)) {
            let mut state = state;
            // An unchanged cover (a data URL, often 50-300 KB) stays out of the event: every timeline or play / pause
            // update re-sent it to each webview, which parsed it on its main thread. `coverKept`: keep the one you have.
            let cover_kept = state.thumbnail.is_some() && last_sent.as_ref().is_some_and(|l| l.thumbnail == state.thumbnail);
            let cover = if cover_kept { state.thumbnail.take() } else { None };
            emit_media_state(&app, &MediaEvent { state: &state, cover_kept });
            state.thumbnail = state.thumbnail.take().or(cover);
            last_sent = Some(state);
        }
        // Only wake audio on playback transitions or every 3rd active tick (for loopback recovery),
        // instead of poking the audio thread every second while loopback is already healthy.
        if playing {
            playing_ticks = playing_ticks.wrapping_add(1);
        } else {
            playing_ticks = 0;
        }
        if playing != was_playing || (playing && playing_ticks % 3 == 0) {
            super::audio::refresh_music();
        }
    }
}

/// `media:state` payload: the state, its cover left out when `cover_kept`.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct MediaEvent<'a> {
    #[serde(flatten)]
    state: &'a MediaState,
    cover_kept: bool,
}

pub fn start(app: AppHandle) {
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    if SENDER.set(parking_lot::Mutex::new(tx)).is_err() { return; }
    let _ = LATEST.set(parking_lot::Mutex::new(MediaState::default()));
    std::thread::Builder::new()
        .name("lucent-media".into())
        .spawn(move || run(app, rx))
        .expect("spawn media thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_properties_keep_art_only_for_the_same_track() {
        let mut poller = Poller::default();
        let mut state = MediaState { title: "One".into(), ..Default::default() };
        assert!(poller.cover_for(None, &state).is_none());
        poller.cover.as_mut().unwrap().data = Some("png".into());
        assert_eq!(poller.cover_for(None, &state).as_deref(), Some("png"));
        state.title = "Two".into();
        assert!(poller.cover_for(None, &state).is_none());
    }

    #[test]
    fn timeline_drift_skips_events_but_seeks_and_pauses_emit() {
        let a = MediaState { status: "Playing".into(), position_at: 1000, duration_ms: 60000, ..Default::default() };
        let mut b = MediaState { position_at: 9000, position_ms: 8030, ..a.clone() };
        assert!(!b.changed(&a));
        b.position_ms = 19000;
        assert!(b.changed(&a));
        b.status = "Paused".into();
        b.position_ms = 0;
        assert!(b.changed(&a));
    }

    #[test]
    fn waves_need_playback_and_a_visible_glass_dock() {
        let (mut s, _) = crate::storage::settings::Settings::parse(r#"{"schema":8,"theme":"liquid-glass",
            "glassBulge":true,"musicAmbiance":true,"ecoMode":false,"dockAllMonitors":true}"#);
        let mut media = MediaState { available: true, status: "Playing".into(), ..Default::default() };
        assert!(waves_enabled(&s, &media, true, false));
        assert!(waves_enabled(&s, &media, false, true));
        assert!(!waves_enabled(&s, &media, false, false));
        s.dock_all_monitors = false;
        assert!(!waves_enabled(&s, &media, false, true));
        let enabled = |s: &crate::storage::settings::Settings| waves_enabled(s, &media, true, false);
        s.eco_mode = true;
        assert!(!enabled(&s));
        s.eco_mode = false;
        s.clear_mode = true;
        assert!(!enabled(&s));
        s.clear_mode = false;
        s.music_ambiance = false;
        assert!(!enabled(&s));
        s.music_ambiance = true;
        s.glass_bulge = false;
        assert!(!enabled(&s));
        s.glass_bulge = true;
        assert!(enabled(&s));
        for status in ["Paused", "Stopped", "Closed"] {
            media.status = status.into();
            assert!(!waves_enabled(&s, &media, true, true));
        }
    }

    #[test]
    #[ignore = "requires a Windows media session with artwork"]
    fn live_playback_and_cover() {
        let _com = crate::win32::ComApartment::mta();
        let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().unwrap().join().unwrap();
        let mut poller = Poller::default();
        let state = poller.snapshot(&manager, false);
        assert!(state.available);
        let cover = state.thumbnail.as_deref().expect("SMTC artwork");
        eprintln!("playback status={}", state.status);
        eprintln!("PWA={}, title={}, cover bytes={}", state.source_app.contains("._crx_"), !state.title.is_empty(), cover.len());
        let (prefix, encoded) = cover.split_once(',').unwrap();
        let bytes = STANDARD.decode(encoded).unwrap();
        assert!(prefix.starts_with("data:image/") && !bytes.is_empty());
    }

    #[test]
    fn cover_type_comes_from_its_bytes() {
        assert_eq!(image_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A]), Some("image/png"));
        assert_eq!(image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(image_mime(b"RIFF\x10\x00\x00\x00WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(image_mime(b"<svg"), None);
        assert_eq!(image_mime(&[]), None);
    }

    #[test]
    fn a_kept_cover_stays_out_of_the_media_event() {
        let state = MediaState { available: true, title: "Song".into(), ..Default::default() };
        let json = serde_json::to_value(MediaEvent { state: &state, cover_kept: true }).unwrap();
        assert_eq!(json["coverKept"], true);
        assert_eq!(json["title"], "Song");
        assert!(json["thumbnail"].is_null());
    }

    fn cand(aumid: &str, status: Status, is_current: bool) -> Candidate {
        Candidate { aumid: aumid.into(), status, is_current }
    }

    #[test]
    fn playing_liner_beats_the_current_browser_tab() {
        let sessions = [cand("chrome.exe", Status::Playing, true), cand("Spotify.exe", Status::Playing, false), cand("Liner.exe", Status::Playing, false)];
        assert_eq!(pick_session(&sessions), Some(2));
    }

    #[test]
    fn playing_browser_beats_paused_liner() {
        let sessions = [cand("MSEdge", Status::Playing, true), cand("com.liner.desktop", Status::Paused, false)];
        assert_eq!(pick_session(&sessions), Some(0));
    }

    #[test]
    fn playing_liner_beats_paused_liner() {
        let sessions = [cand("Liner", Status::Paused, true), cand("LINER.EXE", Status::Playing, false)];
        assert_eq!(pick_session(&sessions), Some(1));
    }

    #[test]
    fn stopped_liner_yields_to_active_players() {
        let sessions = [cand("Liner.exe", Status::Stopped, false), cand("Spotify.exe", Status::Paused, false), cand("vlc.exe", Status::Playing, false)];
        assert_eq!(pick_session(&sessions), Some(2));
        assert_eq!(pick_session(&sessions[..2]), Some(1));
        assert_eq!(pick_session(&sessions[..1]), Some(0));
    }

    #[test]
    fn without_liner_the_current_session_wins_ties() {
        let sessions = [cand("chrome.exe", Status::Playing, false), cand("Spotify.exe", Status::Playing, true)];
        assert_eq!(pick_session(&sessions), Some(1));
        let paused_current = [cand("chrome.exe", Status::Playing, false), cand("Spotify.exe", Status::Paused, true)];
        assert_eq!(pick_session(&paused_current), Some(0));
    }

    #[test]
    fn winrt_time_converts_to_unix_ms() {
        // 2026-01-01T00:00:00Z
        assert_eq!(unix_ms(134_116_992_000_000_000), 1_767_225_600_000);
    }

    #[test]
    fn moving_timeline_recovers_stale_status_but_a_seek_or_pause_does_not() {
        let mut progress = Progress::default();
        let mut sample = |title: &str, status: &str, position_ms, position_at| {
            let mut state = MediaState { title: title.into(), status: status.into(), position_ms, position_at, ..Default::default() };
            progress.observe(&mut state, false);
            state.status
        };
        assert_eq!(sample("a", "Paused", 0, 1000), "Paused");
        assert_eq!(sample("a", "Paused", 1000, 2000), "Paused");
        assert_eq!(sample("a", "Paused", 2000, 3000), "Playing");
        assert_eq!(sample("a", "Paused", 2000, 3000), "Paused");
        assert_eq!(sample("a", "Paused", 42000, 4000), "Paused");
        assert_eq!(sample("a", "Changing", 43000, 5000), "Changing");
        assert_eq!(sample("b", "Unknown", 44000, 6000), "Unknown");
        assert_eq!(sample("b", "Stopped", 45000, 7000), "Stopped");
    }

    #[test]
    fn silent_or_isolated_audio_samples_do_not_start_a_paused_track() {
        let mut progress = Progress::default();
        let mut state = MediaState { title: "track".into(), ..Default::default() };
        for (audible, playing) in [(false, false), (true, false), (false, false), (true, false), (true, true), (false, false)] {
            state.status = "Paused".into();
            progress.observe(&mut state, audible);
            assert_eq!(state.status == "Playing", playing);
        }
    }

    #[test]
    fn no_sessions_picks_nothing() {
        assert_eq!(pick_session(&[]), None);
    }

    #[test]
    fn playing_before_paused_with_liner_priority_within_each() {
        let ranks = [
            session_rank("Liner.exe", Status::Playing),
            session_rank("Spotify.exe", Status::Playing),
            session_rank("Liner.exe", Status::Paused),
            session_rank("Spotify.exe", Status::Paused),
            session_rank("Liner.exe", Status::Changing),
            session_rank("Spotify.exe", Status::Closed),
        ];
        assert!(ranks.windows(2).all(|pair| pair[0] < pair[1]), "{ranks:?}");
    }

    fn obs(status: Status, track: &str, position: i64) -> Observed {
        Observed { status, track: track.into(), position, updated: position }
    }

    #[test]
    fn acknowledgement_tracks_the_requested_state() {
        let playing = obs(Status::Playing, "a|b", 10);
        let paused = obs(Status::Paused, "a|b", 10);
        assert!(acknowledged(MediaCommand::Pause, &playing, &paused));
        assert!(!acknowledged(MediaCommand::Pause, &playing, &playing));
        assert!(acknowledged(MediaCommand::Play, &paused, &playing));
        assert!(!acknowledged(MediaCommand::Play, &paused, &paused));
        assert!(acknowledged(MediaCommand::TogglePlayPause, &playing, &paused));
        assert!(!acknowledged(MediaCommand::TogglePlayPause, &paused, &paused));
        assert!(acknowledged(MediaCommand::Next, &playing, &obs(Status::Playing, "c|d", 10)));
        assert!(acknowledged(MediaCommand::Previous, &playing, &obs(Status::Playing, "a|b", 0)));
        assert!(!acknowledged(MediaCommand::Next, &playing, &playing));
    }

    #[test]
    fn media_key_fallback_fires_only_when_unacknowledged() {
        use MediaCommand::*;
        // Acknowledged by the renderer: never double-fire.
        for command in [TogglePlayPause, Pause, Play, Next, Previous] {
            assert!(!needs_media_key(command, true, true, true, Status::Playing));
        }
        // Accepted but ignored for 250 ms.
        assert!(needs_media_key(Pause, true, true, false, Status::Playing));
        assert!(needs_media_key(Next, true, true, false, Status::Playing));
        assert!(needs_media_key(TogglePlayPause, true, true, false, Status::Paused));
        // Capability false / rejected.
        assert!(needs_media_key(Previous, false, false, false, Status::Playing));
        assert!(needs_media_key(Play, true, false, false, Status::Paused));
        // The play/pause key toggles: never send it when already in the requested state.
        assert!(!needs_media_key(Pause, false, false, false, Status::Paused));
        assert!(!needs_media_key(Play, false, false, false, Status::Playing));
    }

    #[test]
    fn media_keys_map_to_commands() {
        assert_eq!(media_key_for(MediaCommand::TogglePlayPause), VK_MEDIA_PLAY_PAUSE);
        assert_eq!(media_key_for(MediaCommand::Pause), VK_MEDIA_PLAY_PAUSE);
        assert_eq!(media_key_for(MediaCommand::Play), VK_MEDIA_PLAY_PAUSE);
        assert_eq!(media_key_for(MediaCommand::Next), VK_MEDIA_NEXT_TRACK);
        assert_eq!(media_key_for(MediaCommand::Previous), VK_MEDIA_PREV_TRACK);
    }

    #[test]
    fn crossfade_metadata_falls_back_to_window_then_held() {
        let own = resolve_metadata(("Song", "Artist", "Album"), Some(("X".into(), "Y".into())), Some(("H", "I", "J")));
        assert_eq!(own, ("Song".into(), "Artist".into(), "Album".into()));

        let window = resolve_metadata(("", "", ""), Some(("Midnight City".into(), "M83".into())), Some(("H", "I", "J")));
        assert_eq!(window, ("Midnight City".into(), "M83".into(), String::new()));

        let window_no_artist = resolve_metadata(("  ", "Session Artist", ""), Some(("Intro".into(), String::new())), None);
        assert_eq!(window_no_artist, ("Intro".into(), "Session Artist".into(), String::new()));

        let held = resolve_metadata(("", "", ""), None, Some(("Held", "Artist", "Album")));
        assert_eq!(held, ("Held".into(), "Artist".into(), "Album".into()));

        let nothing = resolve_metadata(("", "", ""), None, None);
        assert_eq!(nothing.0, "");
    }
}
