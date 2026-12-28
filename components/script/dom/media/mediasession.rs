/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use embedder_traits::{
    MediaMetadata as EmbedderMediaMetadata, MediaPositionState as EmbedderMediaPositionState,
    MediaSessionActionType, MediaSessionEvent, MediaSessionPlaybackState as PlayerState,
};
use js::context::JSContext;
use rustc_hash::FxBuildHasher;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_constellation_traits::ScriptToConstellationMessage;

use crate::conversions::Convert;
use crate::dom::bindings::callback::{ExceptionHandling, RootedCallback, TracedCallback};
use crate::dom::bindings::codegen::Bindings::HTMLMediaElementBinding::HTMLMediaElementMethods;
use crate::dom::bindings::codegen::Bindings::MediaMetadataBinding::{
    MediaMetadataInit, MediaMetadataMethods,
};
use crate::dom::bindings::codegen::Bindings::MediaSessionBinding::{
    MediaPositionState, MediaSessionAction, MediaSessionActionHandler, MediaSessionMethods,
    MediaSessionPlaybackState,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::trace::HashMapTracedValues;
use crate::dom::html::htmlmediaelement::{HTMLMediaElement, MediaElementWeakRef};
use crate::dom::media::mediametadata::MediaMetadata;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;

#[dom_struct]
pub(crate) struct MediaSession {
    reflector_: Reflector,
    /// <https://w3c.github.io/mediasession/#dom-mediasession-metadata>
    #[no_trace]
    metadata: DomRefCell<Option<EmbedderMediaMetadata>>,
    /// <https://w3c.github.io/mediasession/#dom-mediasession-playbackstate>
    playback_state: DomRefCell<MediaSessionPlaybackState>,
    /// <https://w3c.github.io/mediasession/#supported-media-session-actions>
    action_handlers: DomRefCell<
        HashMapTracedValues<
            MediaSessionActionType,
            TracedCallback<MediaSessionActionHandler>,
            FxBuildHasher,
        >,
    >,
    /// A document has one session but can have several players. The most
    /// recently started player still playing gets the default media actions.
    playing: DomRefCell<Vec<MediaElementWeakRef>>,
    /// When the last player pauses, keep it available for Play.
    paused: DomRefCell<Option<MediaElementWeakRef>>,
}

impl MediaSession {
    fn new_inherited() -> MediaSession {
        MediaSession {
            reflector_: Reflector::new(),
            metadata: DomRefCell::new(None),
            playback_state: DomRefCell::new(MediaSessionPlaybackState::None),
            action_handlers: DomRefCell::new(HashMapTracedValues::new_fx()),
            playing: DomRefCell::new(Vec::new()),
            paused: DomRefCell::new(None),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<MediaSession> {
        reflect_dom_object(cx, Box::new(MediaSession::new_inherited()), window)
    }

    /// The state of the document while any of its players plays.
    pub(crate) fn playing_state(&self) -> Option<PlayerState> {
        let playing = self.playing.borrow();
        let elements = playing.iter().filter_map(MediaElementWeakRef::root);
        PlayerState::of_playing(elements.map(|element| element.is_audible()))
    }

    /// Return the state of the whole document, if this player's change applies to it.
    /// A player may report Paused during preroll without ever having played.
    pub(crate) fn update_playback(
        &self,
        element: &HTMLMediaElement,
        state: PlayerState,
    ) -> Option<PlayerState> {
        let mut playing = self.playing.borrow_mut();
        let mut was_playing = false;
        playing.retain(|entry| {
            let Some(other) = entry.root() else {
                return false;
            };
            if &*other == element {
                was_playing = true;
                return false;
            }
            true
        });
        if state == PlayerState::Playing {
            playing.push(MediaElementWeakRef::new(element));
            *self.paused.borrow_mut() = None;
        }
        drop(playing);
        if let Some(playing_state) = self.playing_state() {
            return (was_playing || state == PlayerState::Playing).then_some(playing_state);
        }

        let mut paused = self.paused.borrow_mut();
        if was_playing && state == PlayerState::Paused {
            *paused = Some(MediaElementWeakRef::new(element));
            return Some(state);
        }
        let last = paused.as_ref().and_then(MediaElementWeakRef::root);
        if state == PlayerState::None_ && last.as_deref() == Some(element) {
            *paused = None;
            return Some(state);
        }
        was_playing.then_some(state)
    }

    pub(crate) fn handle_action(
        &self,
        cx: &mut js::context::JSContext,
        action: MediaSessionActionType,
    ) {
        debug!("Handle media session action {:?}", action);

        if let Some(handler) = self.action_handlers.borrow().get(&action) {
            if handler.Call__(cx, ExceptionHandling::Report).is_err() {
                warn!("Error calling MediaSessionActionHandler callback");
            }
            return;
        }

        // Release both borrows before calling into the element, which can run script.
        let media_instance = self
            .playing
            .borrow()
            .iter()
            .rev()
            .find_map(MediaElementWeakRef::root)
            .or_else(|| {
                self.paused
                    .borrow()
                    .as_ref()
                    .and_then(MediaElementWeakRef::root)
            });
        if let Some(media) = media_instance {
            match action {
                MediaSessionActionType::Play => {
                    let mut realm = enter_auto_realm(cx, self);
                    let mut realm = realm.current_realm();
                    media.Play(&mut realm);
                },
                MediaSessionActionType::Pause => {
                    media.Pause(cx);
                },
                MediaSessionActionType::SeekBackward => {},
                MediaSessionActionType::SeekForward => {},
                MediaSessionActionType::PreviousTrack => {},
                MediaSessionActionType::NextTrack => {},
                MediaSessionActionType::SkipAd => {},
                MediaSessionActionType::Stop => {},
                MediaSessionActionType::SeekTo => {},
            }
        }
    }

    pub(crate) fn send_event(&self, event: MediaSessionEvent) {
        let global = self.global();
        let window = global.as_window();
        let pipeline_id = window.pipeline_id();
        window.send_to_constellation(ScriptToConstellationMessage::MediaSessionEvent(
            pipeline_id,
            event,
        ));
    }

    pub(crate) fn update_title(&self, title: String) {
        let mut metadata = self.metadata.borrow_mut();
        if let Some(ref mut metadata) = *metadata {
            // We only update the title with the data provided by the media
            // player and iff the user did not provide a title.
            if !metadata.title.is_empty() {
                return;
            }
            metadata.title = title;
        } else {
            *metadata = Some(EmbedderMediaMetadata::new(title));
        }
        self.send_event(MediaSessionEvent::SetMetadata(
            metadata.as_ref().unwrap().clone(),
        ));
    }
}

impl MediaSessionMethods<crate::DomTypeHolder> for MediaSession {
    /// <https://w3c.github.io/mediasession/#dom-mediasession-metadata>
    fn GetMetadata(&self, cx: &mut JSContext) -> Option<DomRoot<MediaMetadata>> {
        if let Some(ref metadata) = *self.metadata.borrow() {
            let mut init = MediaMetadataInit::empty();
            init.title = metadata.title.clone().into();
            init.artist = metadata.artist.clone().into();
            init.album = metadata.album.clone().into();
            let global = self.global();
            Some(MediaMetadata::new(cx, global.as_window(), &init))
        } else {
            None
        }
    }

    /// <https://w3c.github.io/mediasession/#dom-mediasession-metadata>
    fn SetMetadata(&self, metadata: Option<&MediaMetadata>) {
        if let Some(metadata) = metadata {
            metadata.set_session(self);
        }

        let global = self.global();
        let window = global.as_window();
        let _metadata = match metadata {
            Some(m) => {
                let title = if m.Title().is_empty() {
                    window.get_url().into_string()
                } else {
                    m.Title().into()
                };
                EmbedderMediaMetadata {
                    title,
                    artist: m.Artist().into(),
                    album: m.Album().into(),
                }
            },
            None => EmbedderMediaMetadata::new(window.get_url().into_string()),
        };

        *self.metadata.borrow_mut() = Some(_metadata.clone());

        self.send_event(MediaSessionEvent::SetMetadata(_metadata));
    }

    /// <https://w3c.github.io/mediasession/#dom-mediasession-playbackstate>
    fn PlaybackState(&self) -> MediaSessionPlaybackState {
        *self.playback_state.borrow()
    }

    /// <https://w3c.github.io/mediasession/#dom-mediasession-playbackstate>
    fn SetPlaybackState(&self, state: MediaSessionPlaybackState) {
        *self.playback_state.borrow_mut() = state;
    }

    /// <https://w3c.github.io/mediasession/#update-action-handler-algorithm>
    fn SetActionHandler(
        &self,
        action: MediaSessionAction,
        handler: Option<RootedCallback<MediaSessionActionHandler>>,
    ) {
        match handler {
            Some(handler) => self
                .action_handlers
                .borrow_mut()
                .insert(action.convert(), handler.to_traced()),
            None => self.action_handlers.borrow_mut().remove(&action.convert()),
        };
    }

    /// <https://w3c.github.io/mediasession/#dom-mediasession-setpositionstate>
    fn SetPositionState(&self, state: &MediaPositionState) -> Fallible<()> {
        // If state is an empty dictionary, clear the position state and abort these steps.
        if state.duration.is_none() && state.position.is_none() && state.playbackRate.is_none() {
            let position_state = EmbedderMediaPositionState::new(0.0, 0.0, 0.0);
            self.send_event(MediaSessionEvent::SetPositionState(position_state));

            return Ok(());
        }

        let duration = if let Some(state_duration) = state.duration {
            // If state’s duration is negative or NaN, throw a TypeError.
            if state_duration < 0.0 || state_duration.is_nan() {
                return Err(Error::Type(c"Duration is negative or NaN".to_owned()));
            }
            state_duration
        } else {
            // If state’s duration is not present, throw a TypeError.
            return Err(Error::Type(c"Duration is not present".to_owned()));
        };

        let position = if let Some(state_position) = state.position {
            // If state’s position is negative or greater than duration, throw a TypeError.
            if *state_position < 0.0 || *state_position > duration {
                return Err(Error::Type(
                    c"Position is negative or greater than duration".to_owned(),
                ));
            }
            *state_position
        } else {
            // If state’s position is not present, set it to zero.
            0.0
        };

        let playback_rate = if let Some(state_playback_rate) = state.playbackRate {
            // If state’s playbackRate is zero, throw a TypeError.
            if *state_playback_rate == 0.0 {
                return Err(Error::Type(c"Playback rate is zero".to_owned()));
            }
            *state_playback_rate
        } else {
            // If state’s playbackRate is not present, set it to 1.0.
            1.0
        };

        // Update the position state and last position updated time.
        let position_state = EmbedderMediaPositionState::new(duration, playback_rate, position);
        self.send_event(MediaSessionEvent::SetPositionState(position_state));

        Ok(())
    }
}

impl Convert<MediaSessionActionType> for MediaSessionAction {
    fn convert(self) -> MediaSessionActionType {
        match self {
            MediaSessionAction::Play => MediaSessionActionType::Play,
            MediaSessionAction::Pause => MediaSessionActionType::Pause,
            MediaSessionAction::Seekbackward => MediaSessionActionType::SeekBackward,
            MediaSessionAction::Seekforward => MediaSessionActionType::SeekForward,
            MediaSessionAction::Previoustrack => MediaSessionActionType::PreviousTrack,
            MediaSessionAction::Nexttrack => MediaSessionActionType::NextTrack,
            MediaSessionAction::Skipad => MediaSessionActionType::SkipAd,
            MediaSessionAction::Stop => MediaSessionActionType::Stop,
            MediaSessionAction::Seekto => MediaSessionActionType::SeekTo,
        }
    }
}
