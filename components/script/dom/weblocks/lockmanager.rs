/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use script_bindings::callback::{RootedCallback, TracedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::generic_channel::{GenericCallback, GenericSend};
use servo_url::ImmutableOrigin;
use storage_traits::weblocks::{
    self, LockRequestId, WebLocksClientId, WebLocksResponse, WebLocksThreadMsg,
};

use crate::dom::abortsignal::AbortAlgorithm;
use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::AbortSignalBinding::AbortSignalMethods;
use crate::dom::bindings::codegen::Bindings::WebLocksBinding::{
    LockGrantedCallback, LockInfo, LockManagerMethods, LockManagerSnapshot, LockMode, LockOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::weblocks::lock::Lock;
use crate::dom::window::Window;
use crate::dom::{RootedPromise, TracedPromise};
use crate::realms::enter_auto_realm;

/// A lock request of this manager that has not been granted yet.
/// <https://w3c.github.io/web-locks/#lock-request>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PendingRequest {
    #[no_trace]
    id: LockRequestId,
    name: DOMString,
    mode: LockMode,
    callback: TracedCallback<LockGrantedCallback>,
    /// <https://w3c.github.io/web-locks/#lock-request-promise>
    promise: TracedPromise,
}

/// A lock granted to this manager that has not been released yet.
/// <https://w3c.github.io/web-locks/#lock-concept>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct HeldLock {
    #[no_trace]
    id: LockRequestId,
    /// <https://w3c.github.io/web-locks/#lock-concept-released-promise>
    released_promise: TracedPromise,
}

/// A query of this manager that has not been answered yet.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PendingQuery {
    id: u64,
    promise: TracedPromise,
}

/// <https://w3c.github.io/web-locks/#api-lock-manager>
#[dom_struct]
pub(crate) struct LockManager {
    reflector_: Reflector,

    requests: DomRefCell<Vec<PendingRequest>>,
    held: DomRefCell<Vec<HeldLock>>,
    queries: DomRefCell<Vec<PendingQuery>>,

    /// The id of the next request or query.
    next_id: Cell<u64>,

    /// Where the lock manager thread sends the outcome of requests and queries.
    #[no_trace]
    callback: DomRefCell<Option<GenericCallback<WebLocksResponse>>>,
}

impl LockManager {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<LockManager> {
        reflect_dom_object(
            cx,
            Box::new(LockManager {
                reflector_: Reflector::new(),
                requests: Default::default(),
                held: Default::default(),
                queries: Default::default(),
                next_id: Cell::new(0),
                callback: Default::default(),
            }),
            global,
        )
    }

    fn next_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    fn client(&self) -> WebLocksClientId {
        self.global().web_locks_client()
    }

    fn origin(&self) -> ImmutableOrigin {
        self.global().obtain_storage_key_for_non_storage_purposes()
    }

    fn send(&self, message: WebLocksThreadMsg) {
        if self.global().storage_threads().send(message).is_err() {
            error!("Could not reach the web locks thread.");
        }
    }

    /// The callback that the lock manager thread answers this manager through.
    fn response_callback(&self) -> GenericCallback<WebLocksResponse> {
        if let Some(callback) = self.callback.borrow().as_ref() {
            return callback.clone();
        }

        let global = self.global();
        let manager = Trusted::new(self);
        // Note: the spec queues these tasks on the web locks task source.
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |response| {
            let Ok(response) = response else {
                return error!("Error in a web locks response.");
            };
            let manager = manager.clone();
            task_source.queue(task!(web_locks_response: move |cx| {
                manager.root().handle_response(cx, response);
            }));
        })
        .expect("Could not create a web locks callback");
        *self.callback.borrow_mut() = Some(callback.clone());
        callback
    }

    fn handle_response(&self, cx: &mut JSContext, response: WebLocksResponse) {
        match response {
            WebLocksResponse::Granted(id) => self.handle_granted(cx, id),
            WebLocksResponse::NotAvailable(id) => self.handle_not_available(cx, id),
            WebLocksResponse::Stolen(id) => self.handle_stolen(cx, id),
            WebLocksResponse::Snapshot { id, snapshot } => self.handle_snapshot(cx, id, snapshot),
        }
    }

    fn take_request(&self, id: LockRequestId) -> Option<PendingRequest> {
        let mut requests = self.requests.borrow_mut();
        let position = requests.iter().position(|request| request.id == id)?;
        Some(requests.remove(position))
    }

    /// Invoke a lock request's callback with `lock`, and return the promise for its result.
    fn invoke_callback(
        &self,
        cx: &mut JSContext,
        callback: &LockGrantedCallback,
        lock: Option<&Lock>,
    ) -> RootedPromise {
        let global = self.global();
        match callback.Call__(cx, lock, ExceptionHandling::Rethrow) {
            Ok(promise) => promise,
            Err(error) => {
                let promise = Promise::new(cx, &global);
                promise.reject_error(cx, error);
                promise
            },
        }
    }

    /// <https://w3c.github.io/web-locks/#request-a-lock>, the steps enqueued on the
    /// lock task queue, where ifAvailable is true and the request is not grantable.
    fn handle_not_available(&self, cx: &mut JSContext, id: LockRequestId) {
        let Some(request) = self.take_request(id) else {
            return;
        };
        let promise = request.promise.root(cx);

        // Step 7.5.1.1: Let r be the result of invoking callback with null as the only
        // argument.
        let result = self.invoke_callback(cx, &request.callback, None);

        // Step 7.5.1.2: Resolve promise with r and abort these steps.
        promise.resolve_native(cx, &result);
    }

    /// <https://w3c.github.io/web-locks/#process-the-lock-request-queue>, the steps
    /// enqueued on callback’s relevant settings object’s responsible event loop.
    fn handle_granted(&self, cx: &mut JSContext, id: LockRequestId) {
        let Some(request) = self.take_request(id) else {
            // Note: the request was aborted after the lock manager granted it, so give
            // the lock back.
            self.send(WebLocksThreadMsg::Release {
                origin: self.origin(),
                client: self.client(),
                id,
            });
            return;
        };
        let global = self.global();
        let released_promise = request.promise.root(cx);
        self.held.borrow_mut().push(HeldLock {
            id,
            released_promise: released_promise.to_traced(),
        });

        // Step 2.9.1 (signal): Remove the abort steps from signal.
        // Note: the abort steps do nothing once the request has left the pending list.

        // Step 2.9.2: Let r be the result of invoking callback with a new Lock object
        // associated with lock as the only argument.
        let lock = Lock::new(cx, &global, request.name.clone(), request.mode);
        let waiting = self.invoke_callback(cx, &request.callback, Some(&lock));

        // Step 2.9.3: Resolve waiting with r.
        // Step 2.10: Upon fulfillment or rejection of waiting, enqueue the steps to
        // release the lock lock on the lock task queue, and settle the released promise
        // the same way.
        let handler = PromiseNativeHandler::new(
            cx,
            &global,
            Some(Box::new(WaitingSettled {
                manager: Dom::from_ref(self),
                id,
                fulfilled: true,
            })),
            Some(Box::new(WaitingSettled {
                manager: Dom::from_ref(self),
                id,
                fulfilled: false,
            })),
        );
        let mut realm = enter_auto_realm(cx, &*global);
        waiting.append_native_handler(&mut realm.current_realm(), &handler);
    }

    /// <https://w3c.github.io/web-locks/#request-a-lock>, step 7.4.1.2: reject the
    /// stolen lock’s released promise with an "AbortError" DOMException.
    fn handle_stolen(&self, cx: &mut JSContext, id: LockRequestId) {
        let lock = {
            let mut held = self.held.borrow_mut();
            let Some(position) = held.iter().position(|lock| lock.id == id) else {
                return;
            };
            held.remove(position)
        };
        let promise = lock.released_promise.root(cx);
        if promise.is_pending() {
            promise.reject_error(cx, Error::Abort(None));
        }
    }

    /// <https://w3c.github.io/web-locks/#release-the-lock>, run once the promise that
    /// the lock’s callback returned settles.
    fn release(
        &self,
        cx: &mut CurrentRealm,
        id: LockRequestId,
        fulfilled: bool,
        value: HandleValue,
    ) {
        let lock = {
            let mut held = self.held.borrow_mut();
            held.iter()
                .position(|lock| lock.id == id)
                .map(|position| held.remove(position))
        };
        self.send(WebLocksThreadMsg::Release {
            origin: self.origin(),
            client: self.client(),
            id,
        });

        // Note: a stolen lock’s released promise is already rejected.
        let Some(lock) = lock else {
            return;
        };
        let promise = lock.released_promise.root(cx);
        if fulfilled {
            promise.resolve(cx, value);
        } else {
            promise.reject(cx, value);
        }
    }

    /// <https://w3c.github.io/web-locks/#request-a-lock>, the abort steps added to
    /// signal.
    pub(crate) fn abort_request(
        &self,
        cx: &mut CurrentRealm,
        id: LockRequestId,
        reason: HandleValue,
    ) {
        // Note: once the request was granted, its abort steps are removed.
        let Some(request) = self.take_request(id) else {
            return;
        };

        // Step 1: Enqueue the steps to abort the request request to the lock task queue.
        self.send(WebLocksThreadMsg::Abort {
            origin: self.origin(),
            client: self.client(),
            id,
        });

        // Step 2: Reject promise with signal’s abort reason.
        request.promise.root(cx).reject(cx, reason);
    }

    fn handle_snapshot(
        &self,
        cx: &mut JSContext,
        id: u64,
        snapshot: weblocks::LockManagerSnapshot,
    ) {
        let query = {
            let mut queries = self.queries.borrow_mut();
            let Some(position) = queries.iter().position(|query| query.id == id) else {
                return;
            };
            queries.remove(position)
        };
        let to_infos = |infos: Vec<weblocks::LockInfo>| {
            infos
                .into_iter()
                .map(|info| LockInfo {
                    name: Some(DOMString::from(info.name)),
                    mode: Some(match info.mode {
                        weblocks::LockMode::Shared => LockMode::Shared,
                        weblocks::LockMode::Exclusive => LockMode::Exclusive,
                    }),
                    clientId: Some(DOMString::from(info.client_id)),
                })
                .collect()
        };

        // Step 6: Resolve promise with a new LockManagerSnapshot whose held member is held
        // and pending member is pending.
        let snapshot = LockManagerSnapshot {
            held: Some(to_infos(snapshot.held)),
            pending: Some(to_infos(snapshot.pending)),
        };
        query.promise.root(cx).resolve_native(cx, &snapshot);
    }

    /// <https://w3c.github.io/web-locks/#dom-lockmanager-request>
    fn request(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        options: &LockOptions,
        callback: RootedCallback<LockGrantedCallback>,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1: Let environment be this’s relevant settings object.
        // Step 2: If environment’s relevant global object’s associated Document is not
        // fully active, then return a promise rejected with an "InvalidStateError"
        // DOMException.
        if global
            .downcast::<Window>()
            .is_some_and(|window| !window.Document().is_fully_active())
        {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        }

        // Step 3: Let manager be the result of obtaining a lock manager given environment.
        // If that returned failure, then return a promise rejected with a "SecurityError"
        // DOMException.
        if global.obtain_storage_key().is_none() {
            promise.reject_error(cx, Error::Security(None));
            return promise;
        }

        // Step 4: If name starts with U+002D HYPHEN-MINUS (-), then return a promise
        // rejected with a "NotSupportedError" DOMException.
        if name.str().starts_with('-') {
            promise.reject_error(cx, Error::NotSupported(None));
            return promise;
        }

        // Step 5: If both options["steal"] and options["ifAvailable"] are true, then
        // return a promise rejected with a "NotSupportedError" DOMException.
        // Step 6: If options["steal"] is true and options["mode"] is not "exclusive", then
        // return a promise rejected with a "NotSupportedError" DOMException.
        // Step 7: If options["signal"] exists, and either of options["steal"] or
        // options["ifAvailable"] is true, then return a promise rejected with a
        // "NotSupportedError" DOMException.
        if (options.steal && options.ifAvailable) ||
            (options.steal && options.mode != LockMode::Exclusive) ||
            (options.signal.is_some() && (options.steal || options.ifAvailable))
        {
            promise.reject_error(cx, Error::NotSupported(None));
            return promise;
        }

        // Step 8: If options["signal"] exists and is aborted, then return a promise
        // rejected with options["signal"]’s abort reason.
        if let Some(signal) = options.signal.as_ref() &&
            signal.aborted()
        {
            rooted!(&in(cx) let mut reason = js::jsval::UndefinedValue());
            signal.Reason(reason.handle_mut());
            promise.reject(cx, reason.handle());
            return promise;
        }

        // Step 9: Let promise be a new promise.
        // Step 10: Request a lock with promise, the current agent, environment’s id,
        // manager, callback, name, options["mode"], options["ifAvailable"],
        // options["steal"], and options["signal"].
        self.request_lock(&promise, name, options, callback);

        // Step 11: Return promise.
        promise
    }

    /// <https://w3c.github.io/web-locks/#request-a-lock>
    fn request_lock(
        &self,
        promise: &RootedPromise,
        name: DOMString,
        options: &LockOptions,
        callback: RootedCallback<LockGrantedCallback>,
    ) {
        let id = LockRequestId(self.next_id());

        // Step 1: Let request be a new lock request.
        self.requests.borrow_mut().push(PendingRequest {
            id,
            name: name.clone(),
            mode: options.mode,
            callback: callback.to_traced(),
            promise: promise.to_traced(),
        });

        // Step 2: If signal is present, then add the algorithm signal to abort the request
        // request with signal.
        if let Some(signal) = options.signal.as_ref() {
            signal.add(&AbortAlgorithm::WebLocks(Dom::from_ref(self), id));
        }

        // Step 3 - 7: Enqueue the remaining steps on the lock task queue.
        let (client, owner) = self.global().use_web_locks();
        self.send(WebLocksThreadMsg::Request {
            origin: self.origin(),
            client,
            owner,
            id,
            name: name.to_string(),
            mode: match options.mode {
                LockMode::Shared => weblocks::LockMode::Shared,
                LockMode::Exclusive => weblocks::LockMode::Exclusive,
            },
            if_available: options.ifAvailable,
            steal: options.steal,
            callback: self.response_callback(),
        });
    }
}

/// Releases a lock once the promise its callback returned settles.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct WaitingSettled {
    manager: Dom<LockManager>,
    #[no_trace]
    id: LockRequestId,
    fulfilled: bool,
}

impl Callback for WaitingSettled {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        self.manager.release(cx, self.id, self.fulfilled, value);
    }
}

impl LockManagerMethods<crate::DomTypeHolder> for LockManager {
    /// <https://w3c.github.io/web-locks/#dom-lockmanager-request>
    fn Request(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        callback: RootedCallback<LockGrantedCallback>,
    ) -> RootedPromise {
        // Step 1: If options was not passed, then let options be a new LockOptions
        // dictionary with default members.
        self.request(cx, name, &LockOptions::empty(), callback)
    }

    /// <https://w3c.github.io/web-locks/#dom-lockmanager-request>
    fn Request_(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        options: &LockOptions,
        callback: RootedCallback<LockGrantedCallback>,
    ) -> RootedPromise {
        self.request(cx, name, options, callback)
    }

    /// <https://w3c.github.io/web-locks/#dom-lockmanager-query>
    fn Query(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1: If this’s relevant global object’s associated Document is not fully
        // active, then return a promise rejected with an "InvalidStateError"
        // DOMException.
        if global
            .downcast::<Window>()
            .is_some_and(|window| !window.Document().is_fully_active())
        {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        }

        // Step 2: Let manager be the result of obtaining a lock manager given this’s
        // relevant settings object. If that returned failure, then return a promise
        // rejected with a "SecurityError" DOMException.
        if global.obtain_storage_key().is_none() {
            promise.reject_error(cx, Error::Security(None));
            return promise;
        }

        // Step 3: Let promise be a new promise.
        // Step 4: Enqueue the steps to snapshot the lock state for manager with promise to
        // the lock task queue.
        let id = self.next_id();
        self.queries.borrow_mut().push(PendingQuery {
            id,
            promise: promise.to_traced(),
        });
        self.send(WebLocksThreadMsg::Query {
            origin: self.origin(),
            id,
            callback: self.response_callback(),
        });

        // Step 5: Return promise.
        promise
    }
}
