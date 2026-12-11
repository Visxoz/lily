// Native Windows SMTC overlay and media keys without souvlaki or WinINet.

use std::{
    ffi::c_void,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use raw_window_handle::{RawWindowHandle, WindowHandle};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        SystemMediaTransportControls, SystemMediaTransportControlsButton,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsDisplayUpdater, SystemMediaTransportControlsTimelineProperties,
    },
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference},
    Win32::{Foundation::HWND, System::WinRT::ISystemMediaTransportControlsInterop},
    core::{HSTRING, Result, factory},
};

const SEEK_STEP: Duration = Duration::from_secs(10);
const TICKS_PER_SEC: f64 = 10_000_000.0;
const MAX_TIMESPAN_SECS: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    // Seeks relative to the current spot in seconds.
    SeekBy(f64),
    SeekTo(f64),
}

// Agile WinRT thumbnail stream built off the UI thread and handed to SMTC.
#[derive(Clone)]
pub struct MediaThumbnail(RandomAccessStreamReference);

const fn assert_send<T: Send>() {}
const _: () = assert_send::<MediaThumbnail>();

// Writes cached cover bytes into an in-memory WinRT stream off the UI thread.
pub fn build_thumbnail(bytes: &[u8]) -> Option<MediaThumbnail> {
    if bytes.is_empty() || u32::try_from(bytes.len()).is_err() {
        return None;
    }
    match thumbnail_from_bytes(bytes) {
        Ok(reference) => Some(MediaThumbnail(reference)),
        Err(e) => {
            log::debug!("could not build media thumbnail: {e:?}");
            None
        }
    }
}

pub struct Controls {
    controls: SystemMediaTransportControls,
    display_updater: SystemMediaTransportControlsDisplayUpdater,
    timeline: SystemMediaTransportControlsTimelineProperties,
    end: TimeSpan,
    pos: TimeSpan,
    button_token: i64,
    position_token: i64,
}

impl Controls {
    pub fn new(
        handle: WindowHandle<'_>,
        on_action: impl Fn(Action) + Send + 'static,
    ) -> Option<Self> {
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return None;
        };
        let hwnd = HWND(win32.hwnd.get() as *mut c_void);
        Self::init(hwnd, on_action)
            .map_err(|e| log::warn!("media controls unavailable: {e:?}"))
            .ok()
    }

    fn init(hwnd: HWND, on_action: impl Fn(Action) + Send + 'static) -> Result<Self> {
        let interop: ISystemMediaTransportControlsInterop =
            factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        // SAFETY: hwnd comes from a borrowed WindowHandle so the window stays live during the call.
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;
        let display_updater = controls.DisplayUpdater()?;
        let timeline = SystemMediaTransportControlsTimelineProperties::new()?;

        controls.SetIsEnabled(true)?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsStopEnabled(true)?;
        controls.SetIsNextEnabled(true)?;
        controls.SetIsPreviousEnabled(true)?;
        controls.SetIsFastForwardEnabled(true)?;
        controls.SetIsRewindEnabled(true)?;
        display_updater.SetType(MediaPlaybackType::Music)?;

        let on_action = Arc::new(Mutex::new(on_action));
        let button_handler: TypedEventHandler<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        > = TypedEventHandler::new({
            let on_action = Arc::clone(&on_action);
            move |_,
                  args: windows::core::Ref<
                '_,
                SystemMediaTransportControlsButtonPressedEventArgs,
            >| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let action = match args.Button()? {
                    SystemMediaTransportControlsButton::Play => Action::Play,
                    SystemMediaTransportControlsButton::Pause => Action::Pause,
                    SystemMediaTransportControlsButton::Stop => Action::Stop,
                    SystemMediaTransportControlsButton::Next => Action::Next,
                    SystemMediaTransportControlsButton::Previous => Action::Previous,
                    SystemMediaTransportControlsButton::FastForward => {
                        Action::SeekBy(SEEK_STEP.as_secs_f64())
                    }
                    SystemMediaTransportControlsButton::Rewind => {
                        Action::SeekBy(-SEEK_STEP.as_secs_f64())
                    }
                    _ => return Ok(()),
                };
                (on_action.lock().unwrap_or_else(PoisonError::into_inner))(action);
                Ok(())
            }
        });
        let button_token = controls.ButtonPressed(&button_handler)?;

        let position_handler: TypedEventHandler<
            SystemMediaTransportControls,
            PlaybackPositionChangeRequestedEventArgs,
        > = TypedEventHandler::new(
            move |_, args: windows::core::Ref<'_, PlaybackPositionChangeRequestedEventArgs>| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let secs = args.RequestedPlaybackPosition()?.Duration.max(0) as f64 / TICKS_PER_SEC;
                (on_action.lock().unwrap_or_else(PoisonError::into_inner))(Action::SeekTo(secs));
                Ok(())
            },
        );
        let position_token = match controls.PlaybackPositionChangeRequested(&position_handler) {
            Ok(token) => token,
            Err(e) => {
                let _ = controls.RemoveButtonPressed(button_token);
                let _ = controls.SetIsEnabled(false);
                return Err(e);
            }
        };

        Ok(Self {
            controls,
            display_updater,
            timeline,
            end: TimeSpan::default(),
            pos: TimeSpan::default(),
            button_token,
            position_token,
        })
    }

    pub fn set_track(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        clear_thumb: bool,
        duration: f64,
    ) {
        if let Err(e) = self.update_track(title, artist, album, clear_thumb, duration) {
            log::debug!("could not update media metadata: {e:?}");
        }
    }

    fn update_track(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        clear_thumb: bool,
        duration: f64,
    ) -> Result<()> {
        self.display_updater.SetType(MediaPlaybackType::Music)?;
        let properties = self.display_updater.MusicProperties()?;
        properties.SetTitle(&HSTRING::from(title))?;
        properties.SetArtist(&HSTRING::from(artist))?;
        properties.SetAlbumTitle(&HSTRING::from(album))?;
        if clear_thumb {
            self.display_updater.SetThumbnail(None)?;
        }
        // Commit text metadata before timeline so a timeline error never drops track info.
        self.display_updater.Update()?;

        let zero = TimeSpan::default();
        self.end = to_timespan(duration);
        self.pos = if clear_thumb || self.end.Duration == 0 {
            zero
        } else {
            TimeSpan {
                Duration: self.pos.Duration.min(self.end.Duration),
            }
        };
        self.timeline.SetStartTime(zero)?;
        self.timeline.SetMinSeekTime(zero)?;
        self.timeline.SetEndTime(self.end)?;
        self.timeline.SetMaxSeekTime(self.end)?;
        self.timeline.SetPosition(self.pos)?;
        self.controls.UpdateTimelineProperties(&self.timeline)?;
        Ok(())
    }

    pub fn set_thumbnail(&mut self, thumb: Option<&MediaThumbnail>) {
        if let Err(e) = self.update_thumbnail(thumb) {
            log::debug!("could not update media thumbnail: {e:?}");
        }
    }

    fn update_thumbnail(&mut self, thumb: Option<&MediaThumbnail>) -> Result<()> {
        self.display_updater.SetThumbnail(thumb.map(|t| &t.0))?;
        self.display_updater.Update()?;
        Ok(())
    }

    // None marks playback stopped.
    pub fn set_state(&mut self, playing: Option<bool>, position: f64) {
        if let Err(e) = self.update_state(playing, position) {
            log::debug!("could not update media playback: {e:?}");
        }
    }

    fn update_state(&mut self, playing: Option<bool>, position: f64) -> Result<()> {
        let status = match playing {
            None => MediaPlaybackStatus::Stopped,
            Some(true) => MediaPlaybackStatus::Playing,
            Some(false) => MediaPlaybackStatus::Paused,
        };
        self.controls.SetPlaybackStatus(status)?;
        let pos = if playing.is_some() && self.end.Duration > 0 {
            TimeSpan {
                Duration: to_timespan(position).Duration.min(self.end.Duration),
            }
        } else {
            TimeSpan::default()
        };
        self.pos = pos;
        self.timeline.SetPosition(pos)?;
        self.controls.UpdateTimelineProperties(&self.timeline)?;
        Ok(())
    }
}

impl Drop for Controls {
    fn drop(&mut self) {
        let _ = self.controls.RemoveButtonPressed(self.button_token);
        let _ = self
            .controls
            .RemovePlaybackPositionChangeRequested(self.position_token);
        let _ = self.controls.SetIsEnabled(false);
    }
}

// Writes cached cover bytes into an in-memory WinRT stream so Windows never fetches URLs.
fn thumbnail_from_bytes(bytes: &[u8]) -> Result<RandomAccessStreamReference> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bytes)?;
    let _ = writer.StoreAsync()?.join()?;
    let _ = writer.DetachStream()?;
    stream.Seek(0)?;
    RandomAccessStreamReference::CreateFromStream(&stream)
}

fn to_timespan(secs: f64) -> TimeSpan {
    if secs.is_finite() && secs > 0.0 {
        TimeSpan::from(Duration::from_secs_f64(secs.min(MAX_TIMESPAN_SECS)))
    } else {
        TimeSpan::default()
    }
}
