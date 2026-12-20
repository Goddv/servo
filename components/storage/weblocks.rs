/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The [lock managers](https://w3c.github.io/web-locks/#lock-manager) of every origin,
//! on a thread of their own. The thread is the
//! [lock task queue](https://w3c.github.io/web-locks/#lock-task-queue): every page and
//! worker of an origin shares its lock manager, whichever process runs them.

use std::collections::VecDeque;
use std::thread;

use indexmap::IndexMap;
use log::warn;
use profile_traits::mem::{ProcessReports, ProfilerChan as MemProfilerChan};
use rustc_hash::FxHashMap;
use servo_base::generic_channel::{self, GenericCallback, GenericReceiver, GenericSender};
use servo_url::ImmutableOrigin;
use storage_traits::weblocks::{
    LockInfo, LockManagerSnapshot, LockMode, LockRequestId, WebLocksClientId, WebLocksResponse,
    WebLocksThreadMsg,
};

pub trait WebLocksThreadFactory {
    fn new(mem_profiler_chan: MemProfilerChan, reporter_name: String) -> Self;
}

impl WebLocksThreadFactory for GenericSender<WebLocksThreadMsg> {
    fn new(mem_profiler_chan: MemProfilerChan, reporter_name: String) -> Self {
        let (chan, port) = generic_channel::channel().expect("Could not create a channel");
        let chan2 = chan.clone();
        thread::Builder::new()
            .name("WebLocksManager".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || WebLocksThread::default().run(port),
                    reporter_name,
                    chan2,
                    WebLocksThreadMsg::CollectMemoryReport,
                );
            })
            .expect("Thread spawning failed");
        chan
    }
}

/// <https://w3c.github.io/web-locks/#lock-request>
struct LockRequest {
    client: WebLocksClientId,
    id: LockRequestId,
    name: String,
    mode: LockMode,
    callback: GenericCallback<WebLocksResponse>,
}

impl LockRequest {
    fn info(&self) -> LockInfo {
        LockInfo {
            name: self.name.clone(),
            mode: self.mode,
            client_id: self.client.to_string(),
        }
    }

    fn send(&self, response: WebLocksResponse) {
        if self.callback.send(response).is_err() {
            warn!("Could not reach the client of a lock request.");
        }
    }
}

/// <https://w3c.github.io/web-locks/#lock-concept>
/// Note: a lock keeps the request it was granted to; they share an id.
type Lock = LockRequest;

/// <https://w3c.github.io/web-locks/#lock-manager>
#[derive(Default)]
struct LockManager {
    /// <https://w3c.github.io/web-locks/#lock-request-queue-map>
    queue_map: IndexMap<String, VecDeque<LockRequest>>,
    /// <https://w3c.github.io/web-locks/#held-lock-set>, in the order the locks were
    /// granted.
    held: Vec<Lock>,
}

impl LockManager {
    fn is_empty(&self) -> bool {
        self.held.is_empty() && self.queue_map.is_empty()
    }

    /// <https://w3c.github.io/web-locks/#lock-request-grantable>, for a request that is
    /// at `position` in its queue, or not in it yet.
    fn is_grantable(&self, name: &str, mode: LockMode, position: Option<usize>) -> bool {
        // Step 7: If queue is not empty and request is not the first item in queue, then
        // return false.
        let queue_is_empty = self.queue_map.get(name).is_none_or(VecDeque::is_empty);
        if !queue_is_empty && position != Some(0) {
            return false;
        }
        let mut held = self.held.iter().filter(|lock| lock.name == name);
        match mode {
            // Step 8: If mode is "exclusive", then return true if no lock in held has a
            // name that equals name, and false otherwise.
            LockMode::Exclusive => held.next().is_none(),
            // Step 9: Otherwise, mode is "shared"; return true if no lock in held has mode
            // "exclusive" and has a name that equals name, and false otherwise.
            LockMode::Shared => held.all(|lock| lock.mode == LockMode::Shared),
        }
    }

    /// <https://w3c.github.io/web-locks/#request-a-lock>, the steps enqueued on the lock
    /// task queue.
    fn request(&mut self, request: LockRequest, if_available: bool, steal: bool) {
        let name = request.name.clone();

        // Step 7.4: If steal is true, then run these steps:
        if steal {
            // Step 7.4.1: For each lock of held: if lock’s name is name, then run these
            // steps:
            // Step 7.4.1.1: Remove lock from held.
            // Step 7.4.1.2: Reject lock’s released promise with an "AbortError"
            // DOMException.
            for lock in self.held.extract_if(.., |lock| lock.name == name) {
                lock.send(WebLocksResponse::Stolen(lock.id));
            }

            // Step 7.4.2: Prepend request in queue.
            self.queue_map
                .entry(name.clone())
                .or_default()
                .push_front(request);
        } else {
            // Step 7.5.1: If ifAvailable is true and request is not grantable, then
            // enqueue the following steps on callback’s relevant settings object’s
            // responsible event loop:
            // Step 7.5.1.1: Let r be the result of invoking callback with null as the only
            // argument.
            // Step 7.5.1.2: Resolve promise with r and abort these steps.
            if if_available && !self.is_grantable(&name, request.mode, None) {
                request.send(WebLocksResponse::NotAvailable(request.id));
                return;
            }

            // Step 7.5.2: Enqueue request in queue.
            self.queue_map
                .entry(name.clone())
                .or_default()
                .push_back(request);
        }

        // Step 7.6: Process the lock request queue queue.
        self.process_queue(&name);
    }

    /// <https://w3c.github.io/web-locks/#process-the-lock-request-queue>
    fn process_queue(&mut self, name: &str) {
        // Step 2: For each request of queue:
        loop {
            let Some(request) = self.queue_map.get(name).and_then(VecDeque::front) else {
                break;
            };

            // Step 2.1: If request is not grantable, then return.
            if !self.is_grantable(name, request.mode, Some(0)) {
                return;
            }

            // Step 2.2: Remove request from queue.
            let Some(request) = self.queue_map.get_mut(name).and_then(VecDeque::pop_front) else {
                break;
            };

            // Step 2.3 - 2.8: Let lock be a new lock with agent, clientId, manager,
            // mode and name of request, and append it to held.
            // Step 2.9: Enqueue the steps that invoke the callback on callback’s relevant
            // settings object’s responsible event loop.
            // Note: the client runs those steps when it is told the request was granted.
            request.send(WebLocksResponse::Granted(request.id));
            self.held.push(request);
        }

        // Note: drop queues that emptied, so that names are not kept forever.
        if self.queue_map.get(name).is_some_and(VecDeque::is_empty) {
            self.queue_map.shift_remove(name);
        }
    }

    /// <https://w3c.github.io/web-locks/#release-the-lock>
    fn release(&mut self, client: WebLocksClientId, id: LockRequestId) {
        // Step 6: Remove lock from the manager’s held lock set.
        // Note: a stolen lock was already removed.
        let Some(position) = self
            .held
            .iter()
            .position(|lock| lock.client == client && lock.id == id)
        else {
            return;
        };
        let lock = self.held.remove(position);

        // Step 7: Process the lock request queue queue.
        self.process_queue(&lock.name);
    }

    /// <https://w3c.github.io/web-locks/#abort-the-request>
    fn abort(&mut self, client: WebLocksClientId, id: LockRequestId) {
        let name = self.queue_map.iter_mut().find_map(|(name, queue)| {
            let position = queue
                .iter()
                .position(|request| request.client == client && request.id == id)?;
            // Step 3: Remove request from queue.
            queue.remove(position);
            Some(name.clone())
        });

        // Step 4: Process the lock request queue queue.
        if let Some(name) = name {
            self.process_queue(&name);
        }
    }

    /// Release the locks of a client whose environment was discarded, and drop its
    /// pending requests.
    fn remove_client(&mut self, client: WebLocksClientId) {
        let mut names: Vec<String> = self
            .held
            .extract_if(.., |lock| lock.client == client)
            .map(|lock| lock.name)
            .collect();
        for (name, queue) in self.queue_map.iter_mut() {
            let before = queue.len();
            queue.retain(|request| request.client != client);
            if queue.len() != before {
                names.push(name.clone());
            }
        }
        names.sort_unstable();
        names.dedup();
        for name in names {
            self.process_queue(&name);
        }
    }

    /// <https://w3c.github.io/web-locks/#snapshot-the-lock-state>
    fn snapshot(&self) -> LockManagerSnapshot {
        // Step 2 - 3: For each queue of manager’s lock request queue map, for each request
        // of queue, append a LockInfo for it to pending.
        let pending = self
            .queue_map
            .values()
            .flatten()
            .map(LockRequest::info)
            .collect();

        // Step 4 - 5: For each lock of manager’s held lock set, append a LockInfo for it
        // to held.
        let held = self.held.iter().map(LockRequest::info).collect();

        LockManagerSnapshot { held, pending }
    }
}

#[derive(Default)]
struct WebLocksThread {
    /// The lock manager of each origin that has locks or lock requests.
    managers: FxHashMap<ImmutableOrigin, LockManager>,
    /// The client that created each dedicated worker client that made lock requests.
    owners: FxHashMap<WebLocksClientId, WebLocksClientId>,
}

impl WebLocksThread {
    fn run(&mut self, port: GenericReceiver<WebLocksThreadMsg>) {
        while let Ok(message) = port.recv() {
            self.handle_message(message);
        }
    }

    /// Run `f` with the lock manager of `origin`, and forget the manager once it has no
    /// locks or requests left.
    fn with_manager<R>(
        &mut self,
        origin: ImmutableOrigin,
        f: impl FnOnce(&mut LockManager) -> R,
    ) -> R {
        let manager = self.managers.entry(origin.clone()).or_default();
        let result = f(manager);
        if manager.is_empty() {
            self.managers.remove(&origin);
        }
        result
    }

    /// Release the locks of a client whose environment was discarded and drop its pending
    /// requests, along with those of the dedicated workers it created, and theirs.
    fn remove_client(&mut self, client: WebLocksClientId) {
        let mut gone = vec![client];
        let mut index = 0;
        while let Some(&parent) = gone.get(index) {
            let children: Vec<_> = self
                .owners
                .iter()
                .filter(|(_, owner)| **owner == parent)
                .map(|(child, _)| *child)
                .collect();
            for child in children {
                self.owners.remove(&child);
                gone.push(child);
            }
            index += 1;
        }
        self.owners.remove(&client);

        for manager in self.managers.values_mut() {
            for client in &gone {
                manager.remove_client(*client);
            }
        }
        self.managers.retain(|_, manager| !manager.is_empty());
    }

    fn handle_message(&mut self, message: WebLocksThreadMsg) {
        match message {
            WebLocksThreadMsg::Request {
                origin,
                client,
                owner,
                id,
                name,
                mode,
                if_available,
                steal,
                callback,
            } => {
                if let Some(owner) = owner {
                    self.owners.insert(client, owner);
                }
                let request = LockRequest {
                    client,
                    id,
                    name,
                    mode,
                    callback,
                };
                self.with_manager(origin, |manager| {
                    manager.request(request, if_available, steal)
                });
            },
            WebLocksThreadMsg::Release { origin, client, id } => {
                self.with_manager(origin, |manager| manager.release(client, id));
            },
            WebLocksThreadMsg::Abort { origin, client, id } => {
                self.with_manager(origin, |manager| manager.abort(client, id));
            },
            WebLocksThreadMsg::Query {
                origin,
                id,
                callback,
            } => {
                let snapshot = self.with_manager(origin, |manager| manager.snapshot());
                if callback
                    .send(WebLocksResponse::Snapshot { id, snapshot })
                    .is_err()
                {
                    warn!("Could not reach the client of a lock query.");
                }
            },
            WebLocksThreadMsg::ClientGone { client } => self.remove_client(client),
            WebLocksThreadMsg::CollectMemoryReport(sender) => {
                sender.send(ProcessReports::new(vec![]));
            },
        }
    }
}
