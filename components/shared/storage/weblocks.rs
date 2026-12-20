/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Messages between script and the thread that holds every origin's
//! [lock manager](https://w3c.github.io/web-locks/#lock-manager).

use malloc_size_of_derive::MallocSizeOf;
use profile_traits::mem::ReportsChan;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericCallback;
use servo_url::ImmutableOrigin;
use uuid::Uuid;

/// Identifies the script environment that made a lock request or holds a lock: a
/// window or a worker. Its string form is the `clientId` of a `LockInfo`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct WebLocksClientId(Uuid);

impl WebLocksClientId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for WebLocksClientId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for WebLocksClientId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Identifies a lock request, and the lock it is granted, within its client.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, MallocSizeOf, PartialEq, Serialize)]
pub struct LockRequestId(pub u64);

/// <https://w3c.github.io/web-locks/#enumdef-lockmode>
#[derive(Clone, Copy, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum LockMode {
    Shared,
    Exclusive,
}

/// A request to the lock manager thread.
#[derive(Debug, Deserialize, Serialize)]
pub enum WebLocksThreadMsg {
    /// <https://w3c.github.io/web-locks/#request-a-lock>, the steps on the lock task queue.
    Request {
        origin: ImmutableOrigin,
        client: WebLocksClientId,
        /// The client of the global that created this one, if it is a dedicated worker.
        owner: Option<WebLocksClientId>,
        id: LockRequestId,
        name: String,
        mode: LockMode,
        if_available: bool,
        steal: bool,
        /// Where the outcome of this request, and the theft of the lock it is granted,
        /// are sent.
        callback: GenericCallback<WebLocksResponse>,
    },
    /// <https://w3c.github.io/web-locks/#release-the-lock>
    Release {
        origin: ImmutableOrigin,
        client: WebLocksClientId,
        id: LockRequestId,
    },
    /// <https://w3c.github.io/web-locks/#abort-the-request>
    Abort {
        origin: ImmutableOrigin,
        client: WebLocksClientId,
        id: LockRequestId,
    },
    /// <https://w3c.github.io/web-locks/#snapshot-the-lock-state>
    Query {
        origin: ImmutableOrigin,
        id: u64,
        callback: GenericCallback<WebLocksResponse>,
    },
    /// The client's environment was discarded: release its locks and drop its pending
    /// requests, and those of the dedicated workers it created.
    ClientGone { client: WebLocksClientId },
    CollectMemoryReport(ReportsChan),
}

/// A reply from the lock manager thread to a client.
#[derive(Debug, Deserialize, Serialize)]
pub enum WebLocksResponse {
    /// The request was granted its lock.
    Granted(LockRequestId),
    /// The request asked for the lock only if it was available, and it was not.
    NotAvailable(LockRequestId),
    /// The lock granted to this request was stolen by another request.
    Stolen(LockRequestId),
    /// The answer to a query.
    Snapshot {
        id: u64,
        snapshot: LockManagerSnapshot,
    },
}

/// <https://w3c.github.io/web-locks/#dictdef-lockinfo>
#[derive(Debug, Deserialize, Serialize)]
pub struct LockInfo {
    pub name: String,
    pub mode: LockMode,
    pub client_id: String,
}

/// <https://w3c.github.io/web-locks/#dictdef-lockmanagersnapshot>
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct LockManagerSnapshot {
    pub held: Vec<LockInfo>,
    pub pending: Vec<LockInfo>,
}
