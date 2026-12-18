/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::{Deref, DerefMut};

use malloc_size_of_derive::MallocSizeOf;
use net_traits::request::RequestBuilder;
use net_traits::response::{OpaqueResponseBody, Response};
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_url::ImmutableOrigin;

use crate::client_storage::StorageProxyMap;

#[derive(Debug, Deserialize, Serialize)]
pub enum CacheStorageError<T> {
    Internal(T),
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CacheStorageThreadHandle {
    sender: GenericSender<CacheStorageThreadMessage>,
}

impl CacheStorageThreadHandle {
    pub fn new(sender: GenericSender<CacheStorageThreadMessage>) -> Self {
        CacheStorageThreadHandle { sender }
    }
}

impl From<CacheStorageThreadHandle> for GenericSender<CacheStorageThreadMessage> {
    fn from(handle: CacheStorageThreadHandle) -> Self {
        handle.sender
    }
}

impl From<GenericSender<CacheStorageThreadMessage>> for CacheStorageThreadHandle {
    fn from(sender: GenericSender<CacheStorageThreadMessage>) -> Self {
        CacheStorageThreadHandle::new(sender)
    }
}

impl Deref for CacheStorageThreadHandle {
    type Target = GenericSender<CacheStorageThreadMessage>;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

impl DerefMut for CacheStorageThreadHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sender
    }
}

/// <https://w3c.github.io/ServiceWorker/#dictdef-cachequeryoptions>
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CacheQueryOptions {
    pub ignore_search: bool,
    pub ignore_method: bool,
    pub ignore_vary: bool,
}

/// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
pub type CacheHandle = GenericCallback<CacheOperation>;

/// The response of an entry of a request response list.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CachedResponse {
    pub response: Response,
    /// <https://fetch.spec.whatwg.org/#concept-internal-response>: the body of an opaque
    /// response, which stays with the network until it is read.
    pub opaque_body: Option<OpaqueResponseBody>,
}

/// <https://w3c.github.io/ServiceWorker/#dfn-cache-batch-operation>
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheOperation {
    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    Keys {
        request: Option<Box<RequestBuilder>>,
        options: CacheQueryOptions,
        callback: GenericCallback<CacheOperationResponse>,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-matchall>
    MatchAll {
        request: Option<Box<RequestBuilder>>,
        options: CacheQueryOptions,
        callback: GenericCallback<CacheOperationResponse>,
    },
    /// Batch Cache Operations with one operation of type "put" for each entry, as
    /// <https://w3c.github.io/ServiceWorker/#cache-put> and
    /// <https://w3c.github.io/ServiceWorker/#cache-addAll> run it.
    Put {
        entries: Vec<(RequestBuilder, CachedResponse)>,
        callback: GenericCallback<CacheOperationResponse>,
    },
    /// Batch Cache Operations with one operation of type "delete", as
    /// <https://w3c.github.io/ServiceWorker/#cache-delete> runs it.
    Delete {
        request: Box<RequestBuilder>,
        options: CacheQueryOptions,
        callback: GenericCallback<CacheOperationResponse>,
    },
}

/// The exception the parallel steps of a cache operation throw.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheOperationError {
    /// <https://webidl.spec.whatwg.org/#exceptiondef-typeerror>
    Type(String),
    /// <https://webidl.spec.whatwg.org/#invalidstateerror>
    InvalidState(String),
    /// <https://webidl.spec.whatwg.org/#operationerror>: the steps could not run.
    Operation(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheOperationResponse {
    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    KeysResult(Result<Vec<RequestBuilder>, CacheOperationError>),
    /// <https://w3c.github.io/ServiceWorker/#cache-matchall>
    MatchAllResult(Result<Vec<CachedResponse>, CacheOperationError>),
    /// <https://w3c.github.io/ServiceWorker/#cache-put>
    PutResult(Result<(), CacheOperationError>),
    /// <https://w3c.github.io/ServiceWorker/#cache-delete>
    DeleteResult(Result<bool, CacheOperationError>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadMessage {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    HasCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    OpenCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    DeleteCache {
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    CacheNames {
        origin: ImmutableOrigin,
        callback: GenericCallback<CacheStorageThreadResponse>,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>
    Match {
        /// `options["cacheName"]`.
        cache_name: Option<String>,
        request: Box<RequestBuilder>,
        options: CacheQueryOptions,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    Exit(GenericSender<()>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadResponse {
    HasCacheResult(Result<bool, String>),
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    OpenCacheResult(Result<CacheHandle, String>),
    DeleteCacheResult(Result<bool, String>),
    CacheNames(Vec<String>),
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>: the responses that match
    /// in the first cache that has one.
    MatchResult(Vec<CachedResponse>),
}
