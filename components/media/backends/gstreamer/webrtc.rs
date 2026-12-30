/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::{cmp, mem};

use glib;
use glib::prelude::*;
use gstreamer;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use gstreamer_sdp;
use gstreamer_webrtc;
use log::warn;
use servo_media_streams::MediaStreamType;
use servo_media_streams::registry::{MediaStreamId, get_stream, unregister_stream};
use servo_media_webrtc::datachannel::DataChannelId;
use servo_media_webrtc::thread::InternalEvent;
use servo_media_webrtc::{WebRtcController as WebRtcThread, *};

use super::BACKEND_BASE_TIME;
use crate::datachannel::GStreamerWebRtcDataChannel;
use crate::media_stream::GStreamerMediaStream;

// TODO:
// - figure out purpose of glib loop

#[derive(Debug, Clone)]
pub struct MLineInfo {
    /// The caps for the given m-line
    caps: gstreamer::Caps,
    /// Whether or not this sink pad has already been connected
    is_used: bool,
    /// The payload value of the given m-line
    payload: i32,
}

#[derive(Clone, Copy)]
struct CandidatePolicy {
    local: bool,
    relay_only: bool,
}

impl CandidatePolicy {
    /// Never publish interface addresses. A relay or server-reflexive
    /// candidate can also carry a host address as its related endpoint.
    fn filter(self, candidate: &str) -> Option<String> {
        let mut fields: Vec<_> = candidate.split_ascii_whitespace().collect();
        if fields.len() < 8 || fields[6] != "typ" || !fields[0].starts_with("candidate:") {
            return None;
        }
        let address = fields[4].parse::<std::net::IpAddr>().ok()?;
        match fields[7] {
            "host" if self.local && address.is_loopback() => {},
            "relay" if !self.local => {},
            "srflx" if !self.local && !self.relay_only && public_endpoint(address) => {},
            _ => return None,
        }
        for pair in fields[8..].chunks_exact_mut(2) {
            match pair[0] {
                "raddr" => pair[1] = if address.is_ipv4() { "0.0.0.0" } else { "::" },
                "rport" => pair[1] = "0",
                _ => {},
            }
        }
        Some(fields.join(" "))
    }
}

fn public_endpoint(address: std::net::IpAddr) -> bool {
    match address.to_canonical() {
        std::net::IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_link_local()
                && !ip.is_loopback()
                && !ip.is_multicast()
                && !ip.is_documentation()
                && !matches!(
                    ip.octets(),
                    [0 | 224..=255, ..] | [100, 64..=127, ..] | [198, 18..=19, ..]
                )
        },
        std::net::IpAddr::V6(ip) => (ip.segments()[0] & 0xe000) == 0x2000,
    }
}

// libnice enumerates every interface when given an empty address list.
// Ask the OS for one default source per family before gathering instead.
// UDP connect selects a route without sending a datagram. The destinations
// are documentation addresses, independent of the site's ICE servers.
fn route_source(destination: IpAddr) -> Option<IpAddr> {
    let source = if destination.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let socket = UdpSocket::bind((source, 0)).ok()?;
    socket.connect((destination, 3478)).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
}

fn ice_sources(config: &IceConfig, route: impl Fn(IpAddr) -> Option<IpAddr>) -> Vec<IpAddr> {
    let mut local = vec![];
    for server in config.stun.iter().chain(&config.turn) {
        let host = url::Url::parse(server).ok();
        let address = match host.as_ref().and_then(url::Url::host_str) {
            Some("127.0.0.1" | "localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Some("[::1]") => IpAddr::V6(Ipv6Addr::LOCALHOST),
            _ => {
                return [
                    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
                    IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
                ]
                .into_iter()
                .filter_map(route)
                .collect();
            },
        };
        if !local.contains(&address) {
            local.push(address);
        }
    }
    if local.is_empty() {
        local.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    local
}

#[cfg(test)]
mod ice_tests {
    use super::*;

    #[test]
    fn loopback_never_asks_for_an_external_route() {
        let mut config = IceConfig {
            stun: None,
            turn: vec![],
            relay_only: false,
            bundle: BundlePolicy::MaxBundle,
        };
        let local = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        assert_eq!(ice_sources(&config, |_| unreachable!()), local);
        config.turn.push("turn://test:pass@127.0.0.1:3478".into());
        config.relay_only = true;
        assert_eq!(ice_sources(&config, |_| unreachable!()), local);
    }

    #[test]
    fn external_ice_uses_only_available_default_routes() {
        let mut config = IceConfig {
            stun: Some("stun://server.example".into()),
            turn: vec![],
            relay_only: false,
            bundle: BundlePolicy::MaxBundle,
        };
        let v4 = "192.0.2.2".parse::<IpAddr>().unwrap();
        let v6 = "2001:db8::2".parse::<IpAddr>().unwrap();
        assert!(ice_sources(&config, |_| None).is_empty());
        assert_eq!(ice_sources(&config, |ip| ip.is_ipv4().then_some(v4)), [v4]);
        assert_eq!(ice_sources(&config, |ip| ip.is_ipv6().then_some(v6)), [v6]);
        config.stun = None;
        config.turn.push("turn://test:pass@127.0.0.1:3478".into());
        config.turn.push("turns://test:pass@server.example".into());
        config.relay_only = true;
        assert_eq!(
            ice_sources(&config, |ip| Some(if ip.is_ipv4() { v4 } else { v6 })),
            [v4, v6]
        );
    }
}

// Own each registry entry as soon as the decoder creates it. A hang-up can
// discard a queued OnAddStream event before the signalling thread sees it.
struct RemoteTrack {
    id: MediaStreamId,
    source: AppSrc,
}

impl Drop for RemoteTrack {
    fn drop(&mut self) {
        // Setting the decoder to NULL does not send EOS to a separate player
        // that still has the track attached.
        let _ = self.source.end_of_stream();
        unregister_stream(&self.id);
    }
}

type RemoteTracks = Mutex<Vec<RemoteTrack>>;

pub struct GStreamerWebRtcController {
    ice: Option<CandidatePolicy>,
    webrtc: gstreamer::Element,
    pipeline: gstreamer::Pipeline,
    /// We can't trigger a negotiation-needed event until we have streams, or otherwise
    /// a createOffer() call will lead to bad SDP. Instead, we delay negotiation.
    delayed_negotiation: bool,
    /// A handle to the event loop abstraction surrounding the webrtc implementations,
    /// which lets gstreamer callbacks send events back to the event loop to run on this object
    thread: WebRtcThread,
    signaller: Box<dyn WebRtcSignaller>,
    /// All the streams that are actually connected to the webrtcbin (i.e., their presence has already
    /// been negotiated)
    streams: Vec<MediaStreamId>,
    receivers: Arc<RemoteTracks>,
    /// Disconnected streams that are waiting to be linked. Streams are
    /// only linked when:
    ///
    /// - An offer is made (all pending streams are flushed)
    /// - An offer is received (all matching pending streams are flushed)
    /// - A stream is added when there is a so-far-disconnected remote-m-line
    ///
    /// In other words, these are all yet to be negotiated
    ///
    /// See link_stream
    pending_streams: Vec<MediaStreamId>,
    /// Each new webrtc stream should have a new payload/pt value, starting at 96
    ///
    /// This is maintained as a known yet-unused payload number, being incremented whenever
    /// we use it, and set to (remote_pt + 1) if the remote sends us a stream with a higher pt
    pt_counter: i32,
    /// We keep track of how many request pads have been created on webrtcbin
    /// so that we can request more to fill in the gaps and acquire a specific pad if necessary
    request_pad_counter: usize,
    /// Streams need to be connected to the relevant sink pad, and we figure this out
    /// by keeping track of the caps of each m-line in the SDP.
    remote_mline_info: Vec<MLineInfo>,
    /// In case we get multiple remote offers, this lets us keep track of which is the newest
    remote_offer_generation: u32,
    _main_loop: glib::MainLoop,
    data_channels: Arc<Mutex<HashMap<DataChannelId, GStreamerWebRtcDataChannel>>>,
    next_data_channel_id: Arc<AtomicUsize>,
}

impl WebRtcControllerBackend for GStreamerWebRtcController {
    fn add_ice_candidate(&mut self, candidate: IceCandidate) -> WebRtcResult {
        self.webrtc.emit_by_name::<()>(
            "add-ice-candidate",
            &[&candidate.sdp_mline_index, &candidate.candidate],
        );
        Ok(())
    }

    fn set_remote_description(
        &mut self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.set_description(desc, DescriptionType::Remote, cb)
    }

    fn set_local_description(
        &mut self,
        desc: SessionDescription,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        self.set_description(desc, DescriptionType::Local, cb)
    }

    fn create_offer(
        &mut self,
        cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        self.flush_pending_streams(true)?;
        self.pipeline.set_state(gstreamer::State::Playing)?;
        let promise = gstreamer::Promise::with_change_func(move |res| {
            if let Ok(Some(reply)) = res {
                on_offer_or_answer_created(SdpType::Offer, reply, cb);
            }
        });

        self.webrtc
            .emit_by_name::<()>("create-offer", &[&None::<gstreamer::Structure>, &promise]);
        Ok(())
    }

    fn create_answer(
        &mut self,
        cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
    ) -> WebRtcResult {
        let promise = gstreamer::Promise::with_change_func(move |res| {
            if let Ok(Some(reply)) = res {
                on_offer_or_answer_created(SdpType::Answer, reply, cb);
            }
        });

        self.webrtc
            .emit_by_name::<()>("create-answer", &[&None::<gstreamer::Structure>, &promise]);
        Ok(())
    }

    fn add_stream(&mut self, stream_id: &MediaStreamId) -> WebRtcResult {
        let stream = get_stream(stream_id).ok_or("Media stream ended")?;
        let mut stream = stream.lock().unwrap();
        let stream = stream
            .as_mut_any()
            .downcast_mut::<GStreamerMediaStream>()
            .ok_or("Does not currently support non-gstreamer streams")?;
        self.link_stream(stream_id, stream, false)?;
        if self.delayed_negotiation {
            self.delayed_negotiation = false;
            self.signaller.on_negotiation_needed(&self.thread);
        }
        Ok(())
    }

    fn create_data_channel(&mut self, init: &DataChannelInit) -> WebRtcDataChannelResult {
        let id = self.next_data_channel_id.fetch_add(1, Ordering::Relaxed);
        let channel = GStreamerWebRtcDataChannel::new(&id, &self.webrtc, &self.thread, init)
            .map_err(WebRtcError::Backend)?;
        self.data_channels.lock().unwrap().insert(id, channel);
        if mem::take(&mut self.delayed_negotiation) {
            self.signaller.on_negotiation_needed(&self.thread);
        }
        Ok(id)
    }

    fn close_data_channel(&mut self, id: &DataChannelId) -> WebRtcResult {
        self.channel(id)?.close();
        Ok(())
    }

    fn send_data_channel_message(
        &mut self,
        id: &DataChannelId,
        message: &DataChannelMessage,
    ) -> WebRtcResult {
        self.channel(id)?.send(message);
        Ok(())
    }

    fn configure(&mut self, config: IceConfig) -> WebRtcResult {
        let local = !config.relay_only && config.turn.is_empty() && config.stun.is_none();
        if self.webrtc.find_property("ice-agent").is_none() {
            return Err("Missing ICE agent".into());
        }
        let agent = self
            .webrtc
            .property::<Option<glib::Object>>("ice-agent")
            .ok_or("Missing ICE agent")?;
        if agent.find_property("ice-tcp").is_none() {
            return Err("Cannot restrict ICE transports".into());
        }
        agent.set_property("ice-tcp", false);
        let sources = ice_sources(&config, route_source);
        if sources.is_empty()
            || glib::subclass::SignalId::lookup("add-local-ip-address", agent.type_()).is_none()
        {
            return Err("Cannot restrict ICE to a local route".into());
        }
        for source in sources {
            if !agent.emit_by_name::<bool>("add-local-ip-address", &[&source.to_string()]) {
                return Err("Cannot bind ICE to the selected route".into());
            }
        }
        if config.relay_only {
            self.webrtc
                .set_property_from_str("ice-transport-policy", "relay");
        } else if let Some(server) = config.stun {
            self.webrtc.set_property("stun-server", server);
        }
        for uri in config.turn {
            if !self.webrtc.emit_by_name::<bool>("add-turn-server", &[&uri]) {
                return Err("Cannot set TURN server".into());
            }
        }
        // webrtcbin has no implementation of balanced. Prefer one transport
        // for the camera, microphone and data channels when bundling.
        let bundle = match config.bundle {
            BundlePolicy::Balanced => BundlePolicy::MaxBundle,
            policy => policy,
        };
        self.webrtc
            .set_property_from_str("bundle-policy", bundle.as_str());
        self.ice = Some(CandidatePolicy {
            local,
            relay_only: config.relay_only,
        });
        Ok(())
    }

    fn internal_event(&mut self, e: thread::InternalEvent) -> WebRtcResult {
        match e {
            InternalEvent::OnNegotiationNeeded => {
                if self.streams.is_empty()
                    && self.pending_streams.is_empty()
                    && self.data_channels.lock().unwrap().is_empty()
                {
                    // we have no streams

                    // If the pipeline starts playing and on-negotiation-needed is present before there are any
                    // media streams, an invalid SDP offer will be created. Therefore, delay emitting the signal
                    self.delayed_negotiation = true;
                } else {
                    self.signaller.on_negotiation_needed(&self.thread);
                }
            },
            InternalEvent::OnIceCandidate(mut candidate) => {
                if let Some(value) = self
                    .ice
                    .and_then(|policy| policy.filter(&candidate.candidate))
                {
                    candidate.candidate = value;
                    self.signaller.on_ice_candidate(&self.thread, candidate);
                }
            },
            InternalEvent::OnAddStream(stream, ty) => {
                self.pipeline.set_state(gstreamer::State::Playing)?;
                self.signaller.on_add_stream(&stream, ty);
            },
            InternalEvent::OnDataChannelEvent(channel_id, event) => {
                // Late notifications must not recreate a closed channel.
                let mut channels = self.data_channels.lock().unwrap();
                if !channels.contains_key(&channel_id) {
                    return Ok(());
                }
                if let DataChannelEvent::Close = event {
                    channels.remove(&channel_id);
                }
                drop(channels);
                self.signaller
                    .on_data_channel_event(channel_id, event, &self.thread);
            },
            InternalEvent::DescriptionAdded(cb, description_type, ty, remote_offer_generation) => {
                if description_type == DescriptionType::Remote
                    && ty == SdpType::Offer
                    && remote_offer_generation == self.remote_offer_generation
                {
                    self.flush_pending_streams(false)?;
                }
                self.pipeline.set_state(gstreamer::State::Playing)?;
                cb();
            },
            InternalEvent::UpdateSignalingState => {
                use gstreamer_webrtc::WebRTCSignalingState::*;
                let val = self
                    .webrtc
                    .property::<gstreamer_webrtc::WebRTCSignalingState>("signaling-state");
                let state = match val {
                    Stable => SignalingState::Stable,
                    HaveLocalOffer => SignalingState::HaveLocalOffer,
                    HaveRemoteOffer => SignalingState::HaveRemoteOffer,
                    HaveLocalPranswer => SignalingState::HaveLocalPranswer,
                    HaveRemotePranswer => SignalingState::HaveRemotePranswer,
                    Closed => SignalingState::Closed,
                    i => {
                        return Err(WebRtcError::Backend(format!(
                            "unknown signaling state: {:?}",
                            i
                        )));
                    },
                };
                self.signaller.update_signaling_state(state);
            },
            InternalEvent::UpdateGatheringState => {
                use gstreamer_webrtc::WebRTCICEGatheringState::*;
                let val = self
                    .webrtc
                    .property::<gstreamer_webrtc::WebRTCICEGatheringState>("ice-gathering-state");
                let state = match val {
                    New => GatheringState::New,
                    Gathering => GatheringState::Gathering,
                    Complete => GatheringState::Complete,
                    i => {
                        return Err(WebRtcError::Backend(format!(
                            "unknown gathering state: {:?}",
                            i
                        )));
                    },
                };
                self.signaller.update_gathering_state(state);
            },
            InternalEvent::UpdateConnectionState => {
                use gstreamer_webrtc::WebRTCPeerConnectionState as State;
                self.signaller.update_connection_state(
                    match self.webrtc.property::<State>("connection-state") {
                        State::New => ConnectionState::New,
                        State::Connecting => ConnectionState::Connecting,
                        State::Connected => ConnectionState::Connected,
                        State::Disconnected => ConnectionState::Disconnected,
                        State::Failed => ConnectionState::Failed,
                        State::Closed => ConnectionState::Closed,
                        _ => return Ok(()),
                    },
                );
            },
            InternalEvent::UpdateIceConnectionState => {
                use gstreamer_webrtc::WebRTCICEConnectionState::*;
                let val = self
                    .webrtc
                    .property::<gstreamer_webrtc::WebRTCICEConnectionState>("ice-connection-state");
                let state = match val {
                    New => IceConnectionState::New,
                    Checking => IceConnectionState::Checking,
                    Connected => IceConnectionState::Connected,
                    Completed => IceConnectionState::Completed,
                    Disconnected => IceConnectionState::Disconnected,
                    Failed => IceConnectionState::Failed,
                    Closed => IceConnectionState::Closed,
                    i => {
                        return Err(WebRtcError::Backend(format!(
                            "unknown ICE connection state: {:?}",
                            i
                        )));
                    },
                };
                self.signaller.update_ice_connection_state(state);
            },
        }
        Ok(())
    }

    fn quit(&mut self) {
        self.signaller.close();
        if let Err(error) = self.pipeline.set_state(gstreamer::State::Null) {
            warn!("Could not stop WebRTC pipeline: {error:?}");
        }
    }
}

impl GStreamerWebRtcController {
    // Drop the lock before invoking GStreamer, which may call us back.
    fn channel(&self, id: &DataChannelId) -> Result<GStreamerWebRtcDataChannel, WebRtcError> {
        self.data_channels
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| WebRtcError::Backend("Unknown data channel".to_owned()))
    }

    fn set_description(
        &mut self,
        desc: SessionDescription,
        description_type: DescriptionType,
        cb: Box<dyn FnOnce() + Send + 'static>,
    ) -> WebRtcResult {
        let ty = match desc.type_ {
            SdpType::Answer => gstreamer_webrtc::WebRTCSDPType::Answer,
            SdpType::Offer => gstreamer_webrtc::WebRTCSDPType::Offer,
            SdpType::Pranswer => gstreamer_webrtc::WebRTCSDPType::Pranswer,
            SdpType::Rollback => gstreamer_webrtc::WebRTCSDPType::Rollback,
        };

        let kind = match description_type {
            DescriptionType::Local => "set-local-description",
            DescriptionType::Remote => "set-remote-description",
        };

        // parse_buffer accepts empty input on some GStreamer versions.
        if desc.sdp.lines().next() != Some("v=0") {
            return Err("Missing SDP version".into());
        }
        let sdp = gstreamer_sdp::SDPMessage::parse_buffer(desc.sdp.as_bytes())?;
        if description_type == DescriptionType::Remote {
            self.remote_offer_generation += 1;
            if desc.type_ == SdpType::Offer {
                self.store_remote_mline_info(&sdp);
                // Reserve sending pads before webrtcbin makes the offered
                // transceivers receive-only. An answer cannot reverse that.
                self.flush_pending_streams(false)?;
            }
        }
        let answer = gstreamer_webrtc::WebRTCSessionDescription::new(ty, sdp);
        let thread = self.thread.clone();
        let remote_offer_generation = self.remote_offer_generation;
        let promise = gstreamer::Promise::with_change_func(move |result| {
            match result {
                Ok(Some(reply)) if reply.has_field("error") => return,
                Err(_) => return,
                _ => {},
            }
            // remote_offer_generation here ensures that DescriptionAdded doesn't
            // connect new tracks for stale remote offer callbacks
            thread.internal_event(InternalEvent::DescriptionAdded(
                cb,
                description_type,
                desc.type_,
                remote_offer_generation,
            ));
        });
        self.webrtc.emit_by_name::<()>(kind, &[&answer, &promise]);
        Ok(())
    }

    fn store_remote_mline_info(&mut self, sdp: &gstreamer_sdp::SDPMessage) {
        self.remote_mline_info.clear();
        for media in sdp.medias() {
            let mut caps = gstreamer::Caps::new_empty();
            let caps_mut = caps.get_mut().expect("Fresh caps should be uniquely owned");
            // Data channels do not have RTP payload numbers. Do not let a
            // malformed media section panic the controller or shift pad indices.
            let mut payload = None;
            if matches!(media.media(), Some("audio" | "video")) {
                for format in media.formats() {
                    let Ok(pt @ 0..=127) = format.parse::<i32>() else {
                        continue;
                    };
                    if let Some(format_caps) = media.caps_from_media(pt) {
                        // Select the negotiated PT for our encoder, not the
                        // first offered codec (often H.264, AV1 or RED).
                        let Some(name) = format_caps
                            .structure(0)
                            .and_then(|caps| caps.get::<String>("encoding-name").ok())
                        else {
                            continue;
                        };
                        if !matches!(
                            (media.media(), name.as_str()),
                            (Some("audio"), "OPUS") | (Some("video"), "VP8")
                        ) {
                            continue;
                        }
                        caps_mut.append(format_caps);
                        payload.get_or_insert(pt);
                        self.pt_counter = cmp::max(self.pt_counter, pt + 1);
                        break;
                    }
                }
            }
            for s in caps_mut.iter_mut() {
                // the caps are application/x-unknown by default, which will fail
                // to intersect
                //
                // see https://gitlab.freedesktop.org/gstreamer/gst-plugins-bad/blob/ba62917fbfd98ea76d4e066a6f18b4a14b847362/ext/webrtc/gstwebrtcbin.c#L2521
                s.set_name("application/x-rtp")
            }
            // This info is not current until the promise from set-remote-description is resolved,
            // to avoid any races where we attempt to link streams before the promise resolves we
            // queue this up in a pending buffer
            self.remote_mline_info.push(MLineInfo {
                caps,
                // XXXManishearth in the (yet unsupported) case of dynamic stream addition and renegotiation
                // this will need to be checked against the current set of streams
                is_used: payload.is_none(),
                payload: payload.unwrap_or_default(),
            });
        }
    }

    /// Streams need to be linked to the correct pads, so we buffer them up until we know enough
    /// to do this.
    ///
    /// When we get a remote offer, we store the relevant m-line information so that we can
    /// pick the correct sink pad and payload. Shortly after we look for any pending streams
    /// and connect them to available compatible m-lines using link_stream.
    ///
    /// When we create an offer, we're controlling the pad order, so we set request_new_pads
    /// to true and forcefully link all pending streams before generating the offer.
    ///
    /// When request_new_pads is false, we may still request new pads, however we only do this for
    /// streams that have already been negotiated by the remote.
    fn link_stream(
        &mut self,
        stream_id: &MediaStreamId,
        stream: &mut GStreamerMediaStream,
        request_new_pads: bool,
    ) -> WebRtcResult {
        let caps = stream.caps();
        let idx = self
            .remote_mline_info
            .iter()
            .enumerate()
            .filter(|(_, x)| !x.is_used)
            .find(|(_, x)| x.caps.can_intersect(caps))
            .map(|x| x.0);
        if let Some(idx) = idx {
            if idx >= self.request_pad_counter {
                for i in self.request_pad_counter..=idx {
                    // webrtcbin needs you to request pads (or use element.link(webrtcbin))
                    // however, it also wants them to be connected in the correct order.
                    //
                    // Here, we make sure all the numbered sink pads have been created beforehand, up to
                    // and including the one we need here.
                    //
                    // An alternate fix is to sort pending_streams according to the m-line index
                    // and just do it in order. This also seems brittle.
                    self.webrtc
                        .request_pad_simple(&format!("sink_{}", i))
                        .ok_or("Cannot request sink pad")?;
                }
                self.request_pad_counter = idx + 1;
            }
            let element = stream.encoded_for(&self.pipeline).map_err(|_| {
                WebRtcError::Backend(String::from("Failed to attach encoding adapters to stream"))
            })?;
            self.remote_mline_info[idx].is_used = true;
            let caps = stream.caps_with_payload(self.remote_mline_info[idx].payload);
            element.set_property("caps", &caps);
            let src = element.static_pad("src").ok_or("Cannot request src pad")?;
            let sink = self
                .webrtc
                .static_pad(&format!("sink_{}", idx))
                .ok_or("Cannot request sink pad")?;
            src.link(&sink)?;
            self.streams.push(*stream_id);
        } else if request_new_pads {
            let element = stream.encoded_for(&self.pipeline).map_err(|_| {
                WebRtcError::Backend(String::from("Failed to attach encoding adapters to stream"))
            })?;
            let caps = stream.caps_with_payload(self.pt_counter);
            self.pt_counter += 1;
            element.set_property("caps", &caps);
            let src = element.static_pad("src").ok_or("Cannot request src pad")?;
            let sink = self
                .webrtc
                .request_pad_simple(&format!("sink_{}", self.request_pad_counter))
                .ok_or("Cannot request sink pad")?;
            self.request_pad_counter += 1;
            src.link(&sink)?;
            self.streams.push(*stream_id);
        } else {
            self.pending_streams.push(*stream_id);
        }
        Ok(())
    }

    /// link_stream, but for all pending streams
    fn flush_pending_streams(&mut self, request_new_pads: bool) -> WebRtcResult {
        let pending_streams = std::mem::take(&mut self.pending_streams);
        for stream_id in pending_streams {
            let stream = get_stream(&stream_id).ok_or("Media stream ended")?;
            let mut stream = stream.lock().unwrap();
            let stream = stream
                .as_mut_any()
                .downcast_mut::<GStreamerMediaStream>()
                .ok_or("Does not currently support non-gstreamer streams")?;
            self.link_stream(&stream_id, stream, request_new_pads)?;
        }
        Ok(())
    }

    fn start_pipeline(&mut self) -> WebRtcResult {
        self.pipeline.add(&self.webrtc)?;

        // gstreamer needs Sync on these callbacks for some reason
        // https://github.com/sdroege/gstreamer-rs/issues/154
        let thread = Mutex::new(self.thread.clone());
        self.webrtc
            .connect("on-ice-candidate", false, move |values| {
                thread
                    .lock()
                    .unwrap()
                    .internal_event(InternalEvent::OnIceCandidate(candidate(values)));
                None
            });

        let thread = Arc::new(Mutex::new(self.thread.clone()));
        self.webrtc.connect_pad_added({
            let receivers = Arc::downgrade(&self.receivers);
            let pipeline_weak = self.pipeline.downgrade();
            move |_element, pad| {
                let Some(pipe) = pipeline_weak.upgrade() else {
                    warn!("Pipeline already deallocated");
                    return;
                };
                process_new_stream(pad, &pipe, thread.clone(), receivers.clone());
            }
        });

        // gstreamer needs Sync on these callbacks for some reason
        // https://github.com/sdroege/gstreamer-rs/issues/154
        let thread = Mutex::new(self.thread.clone());
        self.webrtc
            .connect("on-negotiation-needed", false, move |_values| {
                thread
                    .lock()
                    .unwrap()
                    .internal_event(InternalEvent::OnNegotiationNeeded);
                None
            });

        let thread = Mutex::new(self.thread.clone());
        self.webrtc
            .connect("notify::signaling-state", false, move |_values| {
                thread
                    .lock()
                    .unwrap()
                    .internal_event(InternalEvent::UpdateSignalingState);
                None
            });
        let thread = Mutex::new(self.thread.clone());
        self.webrtc
            .connect("notify::connection-state", false, move |_| {
                thread
                    .lock()
                    .unwrap()
                    .internal_event(InternalEvent::UpdateConnectionState);
                None
            });
        let thread = Mutex::new(self.thread.clone());
        self.webrtc
            .connect("notify::ice-connection-state", false, move |_values| {
                thread
                    .lock()
                    .unwrap()
                    .internal_event(InternalEvent::UpdateIceConnectionState);
                None
            });
        let thread = Mutex::new(self.thread.clone());
        self.webrtc
            .connect("notify::ice-gathering-state", false, move |_values| {
                thread
                    .lock()
                    .unwrap()
                    .internal_event(InternalEvent::UpdateGatheringState);
                None
            });
        let thread = Mutex::new(self.thread.clone());
        let data_channels = self.data_channels.clone();
        let next_data_channel_id = self.next_data_channel_id.clone();
        self.webrtc
            .connect("on-data-channel", false, move |channel| {
                let channel = channel[1]
                    .get::<gstreamer_webrtc::WebRTCDataChannel>()
                    .map_err(|e| e.to_string())
                    .expect("Invalid data channel");
                let id = next_data_channel_id.fetch_add(1, Ordering::Relaxed);
                let thread_ = thread.lock().unwrap().clone();
                let options = DataChannelInit {
                    label: channel.label().unwrap_or_default().to_string(),
                    protocol: channel.protocol().unwrap_or_default().to_string(),
                    ordered: channel.is_ordered(),
                    negotiated: channel.is_negotiated(),
                    id: channel.id().try_into().ok(),
                    max_retransmits: channel.max_retransmits().try_into().ok(),
                    max_packet_life_time: channel.max_packet_lifetime().try_into().ok(),
                };
                // Queue the announcement before connecting any callbacks. The
                // controller takes this same lock before delivering an event,
                // so the channel is registered before its first message.
                let mut channels = data_channels.lock().unwrap();
                thread_.internal_event(InternalEvent::OnDataChannelEvent(
                    id,
                    DataChannelEvent::NewChannel(options),
                ));
                channels.insert(
                    id,
                    GStreamerWebRtcDataChannel::attach(&id, channel, &thread_),
                );
                None
            });

        self.pipeline.set_state(gstreamer::State::Ready)?;
        Ok(())
    }
}

pub fn construct(
    signaller: Box<dyn WebRtcSignaller>,
    thread: WebRtcThread,
) -> Result<GStreamerWebRtcController, WebRtcError> {
    let main_loop = glib::MainLoop::new(None, false);
    let pipeline = gstreamer::Pipeline::with_name("webrtc main");
    pipeline.set_start_time(gstreamer::ClockTime::NONE);
    pipeline.set_base_time(*BACKEND_BASE_TIME);
    pipeline.use_clock(Some(&gstreamer::SystemClock::obtain()));
    let webrtc = gstreamer::ElementFactory::make("webrtcbin")
        .name("sendrecv")
        .build()
        .map_err(|error| format!("webrtcbin element not found: {error:?}"))?;
    let mut controller = GStreamerWebRtcController {
        webrtc,
        ice: None,
        pipeline,
        signaller,
        thread,
        remote_mline_info: vec![],
        streams: vec![],
        receivers: Arc::default(),
        pending_streams: vec![],
        pt_counter: 96,
        request_pad_counter: 0,
        remote_offer_generation: 0,
        delayed_negotiation: false,
        _main_loop: main_loop,
        data_channels: Arc::new(Mutex::new(HashMap::new())),
        next_data_channel_id: Arc::new(AtomicUsize::new(0)),
    };
    controller.start_pipeline()?;
    Ok(controller)
}

fn on_offer_or_answer_created(
    ty: SdpType,
    reply: &gstreamer::StructureRef,
    cb: Box<dyn FnOnce(SessionDescription) + Send + 'static>,
) {
    let Ok(description) = reply.get::<gstreamer_webrtc::WebRTCSessionDescription>(ty.as_str())
    else {
        return;
    };
    if let Ok(sdp) = description.sdp().as_text() {
        // A later offer may contain already gathered host candidates and a
        // default interface address. Expose candidates only through filtered
        // trickle ICE, just as on the initial negotiation.
        let mut public = String::with_capacity(sdp.len());
        for line in sdp.lines() {
            if line.starts_with("a=candidate:") || line.starts_with("a=end-of-candidates") {
                continue;
            }
            if line.starts_with("c=") || line.starts_with("o=") || line.starts_with("a=rtcp:") {
                if let Some((prefix, _)) = line.rsplit_once(" IN IP4 ") {
                    public.push_str(prefix);
                    public.push_str(" IN IP4 0.0.0.0");
                } else if let Some((prefix, _)) = line.rsplit_once(" IN IP6 ") {
                    public.push_str(prefix);
                    public.push_str(" IN IP6 ::");
                } else if line.starts_with("c=IN IP") {
                    public.push_str(if line.starts_with("c=IN IP6 ") {
                        "c=IN IP6 ::"
                    } else {
                        "c=IN IP4 0.0.0.0"
                    });
                } else {
                    public.push_str(line);
                }
            } else {
                public.push_str(line);
            }
            public.push_str("\r\n");
        }
        cb(SessionDescription {
            sdp: public,
            type_: ty,
        });
    }
}

fn process_new_stream(
    pad: &gstreamer::Pad,
    pipe: &gstreamer::Pipeline,
    thread: Arc<Mutex<WebRtcThread>>,
    receivers: Weak<RemoteTracks>,
) {
    if pad.direction() != gstreamer::PadDirection::Src {
        return;
    }
    let Ok(decoder) = gstreamer::ElementFactory::make("decodebin").build() else {
        return;
    };
    decoder.connect_pad_added({
        let pipeline = pipe.downgrade();
        move |_, pad| {
            let Some(pipe) = pipeline.upgrade() else {
                return;
            };
            let Some(receivers) = receivers.upgrade() else {
                return;
            };
            if let Err(error) = on_incoming_decodebin_stream(pad, &pipe, &thread, &receivers) {
                warn!("Could not receive a media track: {error:?}");
            }
        }
    });
    let Some(sink) = decoder.static_pad("sink") else {
        return;
    };
    if pipe.add(&decoder).is_err()
        || pad.link(&sink).is_err()
        || decoder.sync_state_with_parent().is_err()
    {
        warn!("Could not attach the WebRTC decoder");
    }
}

fn on_incoming_decodebin_stream(
    pad: &gstreamer::Pad,
    pipe: &gstreamer::Pipeline,
    thread: &Mutex<WebRtcThread>,
    receivers: &RemoteTracks,
) -> WebRtcResult {
    // The incoming RTP pad can still have template caps. Only once the
    // decoder exposes a raw pad can we reliably identify what it carries.
    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
    let ty = match caps.structure(0).map(|s| s.name().as_str()) {
        Some("video/x-raw") => MediaStreamType::Video,
        Some("audio/x-raw") => MediaStreamType::Audio,
        _ => return Err("Unsupported remote media".into()),
    };
    // Playback and decoding have independent state transitions. Pairing
    // proxy pads mid-stream can deliver a frame before stream-start or
    // segment, leaving playbin with audio and a permanently blank picture.
    // AppSrc emits its own ordered events for the first sample and updates
    // caps on changes. Both pipelines use BACKEND_BASE_TIME.
    let source = AppSrc::builder()
        .format(gstreamer::Format::Time)
        .block(false)
        .build();
    // Allow a short audio burst after packet jitter, but queue only one
    // video frame. A raw audio buffer can cover more than one sample.
    let queue_limit = match ty {
        MediaStreamType::Video => 1,
        MediaStreamType::Audio => gstreamer_audio::AudioInfo::from_caps(&caps)
            .map(|info| (u64::from(info.rate()) * u64::from(info.bpf()) / 25).max(1))
            .unwrap_or(1),
    };
    let receiver = source.downgrade();
    let end = receiver.clone();
    let callbacks = AppSinkCallbacks::builder()
        .new_sample(move |sink| {
            let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
            // Never wait on a page or accumulate stale frames if it has
            // not attached the track yet, is paused or has gone away.
            if let Some(source) = receiver.upgrade() &&
                source.current_state() >= gstreamer::State::Paused &&
                source.current_level_bytes() < queue_limit
            {
                let _ = source.push_sample(&sample);
            }
            Ok(gstreamer::FlowSuccess::Ok)
        })
        .eos(move |_| {
            if let Some(source) = end.upgrade() {
                let _ = source.end_of_stream();
            }
        })
        .build();
    let sink = AppSink::builder()
        .sync(false)
        .async_(false)
        .enable_last_sample(false)
        .wait_on_eos(false)
        .max_buffers(1)
        .callbacks(callbacks)
        .build();
    pipe.add(&sink)?;
    let sinkpad = sink.static_pad("sink").ok_or("Missing decoded track sink")?;
    pad.link(&sinkpad)?;
    sink.sync_state_with_parent()?;
    let stream = GStreamerMediaStream::create_remote(ty, source.clone().upcast());
    receivers.lock().unwrap().push(RemoteTrack { id: stream, source });
    thread
        .lock()
        .unwrap()
        .internal_event(InternalEvent::OnAddStream(stream, ty));
    Ok(())
}

fn candidate(values: &[glib::Value]) -> IceCandidate {
    let _webrtc = values[0]
        .get::<gstreamer::Element>()
        .expect("Invalid argument");
    let sdp_mline_index = values[1].get::<u32>().expect("Invalid argument");
    let candidate = values[2].get::<String>().expect("Invalid argument");

    IceCandidate {
        sdp_mline_index,
        candidate,
    }
}
