/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex, Once};

use glib::prelude::*;
use gstreamer_webrtc::{WebRTCDataChannel, WebRTCDataChannelState};
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{
    DataChannelEvent, DataChannelId, DataChannelInit, DataChannelMessage, DataChannelState,
    WebRtcController as WebRtcThread, WebRtcError,
};

#[derive(Clone)]
pub struct GStreamerWebRtcDataChannel {
    channel: WebRTCDataChannel,
}

impl GStreamerWebRtcDataChannel {
    pub fn new(
        servo_channel_id: &DataChannelId,
        webrtc: &gstreamer::Element,
        thread: &WebRtcThread,
        init: &DataChannelInit,
    ) -> Result<Self, String> {
        let label = &init.label;
        let mut init_struct = gstreamer::Structure::builder("options")
            .field("ordered", init.ordered)
            .field("protocol", &init.protocol)
            .field("negotiated", init.negotiated)
            .build();

        if let Some(max_packet_life_time) = init.max_packet_life_time {
            init_struct.set_value(
                "max-packet-lifetime",
                (max_packet_life_time as i32).to_send_value(),
            );
        }

        if let Some(max_retransmits) = init.max_retransmits {
            init_struct.set_value("max-retransmits", (max_retransmits as i32).to_send_value());
        }

        if let Some(id) = init.id {
            init_struct.set_value("id", (id as i32).to_send_value());
        }

        // A second channel on an established SCTP association can open
        // before create-data-channel returns. GStreamer 1.22+ emits
        // prepare-data-channel synchronously before starting negotiation.
        // Our controller serializes local creates. Remote channels can
        // arrive concurrently and are announced separately by webrtcbin.
        let id = *servo_channel_id;
        let thread = thread.clone();
        let installed = Arc::new(Once::new());
        let install = move |channel: &WebRTCDataChannel| {
            installed.call_once(|| Self::watch(id, channel, &thread, true));
        };
        let prepare =
            glib::subclass::SignalId::lookup("prepare-data-channel", webrtc.type_()).map(|_| {
                let install = install.clone();
                webrtc.connect("prepare-data-channel", false, move |values| {
                    if values[2].get::<bool>().ok()? {
                        install(&values[1].get::<WebRTCDataChannel>().ok()?);
                    }
                    None
                })
            });

        let channel = webrtc.emit_by_name::<Option<WebRTCDataChannel>>(
            "create-data-channel",
            &[&label, &init_struct],
        );
        if let Some(handler) = prepare {
            webrtc.disconnect(handler);
        }
        let channel =
            channel.ok_or_else(|| "GStreamer did not create the data channel".to_owned())?;
        // Older GStreamer versions have no preparation signal.
        install(&channel);
        Ok(Self { channel })
    }

    pub fn attach(id: &DataChannelId, channel: WebRTCDataChannel, thread: &WebRtcThread) -> Self {
        Self::watch(*id, &channel, thread, false);
        Self { channel }
    }

    fn watch(id: DataChannelId, channel: &WebRTCDataChannel, thread: &WebRtcThread, local: bool) {
        let thread = thread.clone();
        let post = move |event| {
            thread.internal_event(InternalEvent::OnDataChannelEvent(id, event));
        };
        let error = post.clone();
        channel.connect_on_error(move |_, reason| {
            error(DataChannelEvent::Error(WebRtcError::Backend(
                reason.to_string(),
            )));
        });
        let text = post.clone();
        channel.connect_on_message_string(move |_, message| {
            if let Some(message) = message {
                text(DataChannelEvent::OnMessage(DataChannelMessage::Text(
                    message.to_owned(),
                )));
            }
        });
        let binary = post.clone();
        channel.connect_on_message_data(move |_, message| {
            if let Some(message) = message {
                binary(DataChannelEvent::OnMessage(DataChannelMessage::Binary(
                    message.to_vec(),
                )));
            }
        });

        // GStreamer notifies ready-state before emitting on-open/on-close.
        // Observe just this one sequence and reconcile immediately after
        // connecting. A racing notification and snapshot must not deliver
        // duplicate events. The remote browser-side NewChannel handler
        // already dispatches open after its datachannel event.
        let last = Arc::new(Mutex::new(if local {
            WebRTCDataChannelState::Connecting
        } else {
            WebRTCDataChannelState::Open
        }));
        let observe = move |channel: &WebRTCDataChannel| {
            let mut last = last.lock().unwrap();
            let next = channel.ready_state();
            if next <= *last {
                return;
            }
            let event = match next {
                WebRTCDataChannelState::Open => {
                    DataChannelEvent::Open(channel.id().try_into().ok())
                },
                WebRTCDataChannelState::Closing => {
                    DataChannelEvent::StateChange(DataChannelState::Closing)
                },
                WebRTCDataChannelState::Closed => DataChannelEvent::Close,
                _ => return,
            };
            *last = next;
            post(event);
        };
        channel.connect_ready_state_notify(observe.clone());
        observe(channel);
    }

    pub fn send(&self, message: &DataChannelMessage) {
        match message {
            DataChannelMessage::Text(text) => self.channel.send_string(Some(text)),
            DataChannelMessage::Binary(data) => self
                .channel
                .send_data(Some(&glib::Bytes::from(data.as_slice()))),
        }
    }

    pub fn close(&self) {
        self.channel.close()
    }
}
