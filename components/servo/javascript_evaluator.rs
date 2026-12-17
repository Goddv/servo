/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use embedder_traits::{Frame, JSValue, JavaScriptEvaluationError, JavaScriptEvaluationId};
use rustc_hash::FxHashMap;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::EmbedderToConstellationMessage;

use crate::proxies::ConstellationProxy;

struct PendingEvaluation {
    callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
}

pub(crate) struct JavaScriptEvaluator {
    current_id: JavaScriptEvaluationId,
    constellation_proxy: ConstellationProxy,
    pending_evaluations: FxHashMap<JavaScriptEvaluationId, PendingEvaluation>,
    pending_frame_lists: FxHashMap<JavaScriptEvaluationId, Box<dyn FnOnce(Vec<Frame>)>>,
}

impl JavaScriptEvaluator {
    pub(crate) fn new(constellation_proxy: ConstellationProxy) -> Self {
        Self {
            current_id: JavaScriptEvaluationId(0),
            constellation_proxy,
            pending_evaluations: Default::default(),
            pending_frame_lists: Default::default(),
        }
    }

    fn generate_id(&mut self) -> JavaScriptEvaluationId {
        let next_id = JavaScriptEvaluationId(self.current_id.0 + 1);
        std::mem::replace(&mut self.current_id, next_id)
    }

    pub(crate) fn evaluate(
        &mut self,
        webview_id: WebViewId,
        script: String,
        callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
    ) {
        let evaluation_id = self.generate_id();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::EvaluateJavaScript(
                webview_id,
                evaluation_id,
                script,
            ));
        self.pending_evaluations
            .insert(evaluation_id, PendingEvaluation { callback });
    }

    pub(crate) fn evaluate_in_frame(
        &mut self,
        webview_id: WebViewId,
        frame: PipelineId,
        script: String,
        callback: Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>,
    ) {
        let evaluation_id = self.generate_id();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::EvaluateJavaScriptInFrame(
                webview_id,
                frame,
                evaluation_id,
                script,
            ));
        self.pending_evaluations
            .insert(evaluation_id, PendingEvaluation { callback });
    }

    pub(crate) fn list_frames(
        &mut self,
        webview_id: WebViewId,
        callback: Box<dyn FnOnce(Vec<Frame>)>,
    ) {
        let request_id = self.generate_id();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::ListFrames(webview_id, request_id));
        self.pending_frame_lists.insert(request_id, callback);
    }

    /// The callback waiting for a list of frames. It is handed back rather than called
    /// here, so it can start another evaluation once this evaluator is no longer borrowed.
    pub(crate) fn take_frame_list_callback(
        &mut self,
        request_id: JavaScriptEvaluationId,
    ) -> Option<Box<dyn FnOnce(Vec<Frame>)>> {
        self.pending_frame_lists.remove(&request_id)
    }

    /// The callback waiting for an evaluation's result, handed back for the same reason as
    /// [`Self::take_frame_list_callback`]'s.
    pub(crate) fn take_evaluation_callback(
        &mut self,
        evaluation_id: JavaScriptEvaluationId,
    ) -> Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)> {
        self.pending_evaluations
            .remove(&evaluation_id)
            .expect("Received request to finish unknown JavaScript evaluation.")
            .callback
    }
}
