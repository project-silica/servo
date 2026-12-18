/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{Receiver, Sender, select, unbounded};
use http::Method;
use indexmap::IndexMap;
use log::error;
use net_traits::fetch::headers::{get_decode_and_split_header_name, get_value_from_header_list};
use net_traits::request::RequestBuilder;
use net_traits::response::Response;
use parking_lot::Mutex;
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, RoutedReceiver};
use servo_url::ImmutableOrigin;
use storage_traits::cache_storage::{
    CacheHandle, CacheOperation, CacheOperationError, CacheOperationResponse, CacheQueryOptions,
    CacheStorageError, CacheStorageThreadHandle, CacheStorageThreadMessage,
    CacheStorageThreadResponse, CachedResponse,
};
use storage_traits::client_storage::StorageProxyMap;
use url::Position;

trait CacheStorageEngine {
    type Error: Debug;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn has_cache(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
    ) -> Result<bool, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    fn open_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: String,
        proxy_map: &StorageProxyMap,
    ) -> Result<CacheHandle, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
    fn cache_names(&self, origin: &ImmutableOrigin) -> Vec<String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn delete_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        proxy_map: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>
    fn match_response(
        &self,
        origin: &ImmutableOrigin,
        cache_name: Option<&str>,
        request: &RequestBuilder,
        options: &CacheQueryOptions,
    ) -> Vec<CachedResponse>;
}

/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>
struct RequestResponseList {
    /// A list of tuples consisting of a request (a request) and a response (a response)
    list: Vec<(RequestBuilder, CachedResponse)>,
}

/// <https://w3c.github.io/ServiceWorker/#request-matches-cached-item-algorithm>
fn request_matches_cached_item(
    query: &RequestBuilder,
    request: &RequestBuilder,
    response: &Response,
    options: &CacheQueryOptions,
) -> bool {
    // Step 1: If options["ignoreMethod"] is false and request’s method is not `GET`, return false.
    if !options.ignore_method && request.method != Method::GET {
        return false;
    }

    // Step 2: Let queryURL be requestQuery’s url.
    // Step 3: Let cachedURL be request’s url.
    // Step 4: If options["ignoreSearch"] is true, then:
    // Step 4.1: Set cachedURL’s query to the empty string.
    // Step 4.2: Set queryURL’s query to the empty string.
    let end = if options.ignore_search {
        Position::AfterPath
    } else {
        Position::AfterQuery
    };
    // Step 5: If queryURL does not equal cachedURL with the exclude fragment flag set, then return
    // false.
    if query.url[..end] != request.url[..end] {
        return false;
    }

    // Step 6: If response is null, options["ignoreVary"] is true, or response’s header list does
    // not contain `Vary`, then return true.
    if options.ignore_vary {
        return true;
    }
    // Step 7: Let fieldValues be the list containing the elements corresponding to the field-values
    // of the Vary header for the value of the header with name `Vary`.
    let Some(fields) = get_decode_and_split_header_name("vary", &response.headers) else {
        return true;
    };
    // Step 8: For each fieldValue in fieldValues:
    // Step 8.1: If fieldValue matches "*", or the combined value given fieldValue and request’s
    // header list does not match the combined value given fieldValue and requestQuery’s header
    // list, then return false.
    // Step 9: Return true.
    fields.iter().all(|field| {
        field != "*" &&
            get_value_from_header_list(field, &request.headers) ==
                get_value_from_header_list(field, &query.headers)
    })
}

impl RequestResponseList {
    /// <https://w3c.github.io/ServiceWorker/#query-cache-algorithm>, with a null request standing
    /// for every entry, as the callers do when their request is omitted.
    fn query<'a>(
        &'a self,
        request: Option<&'a RequestBuilder>,
        options: &'a CacheQueryOptions,
    ) -> impl Iterator<Item = &'a (RequestBuilder, CachedResponse)> {
        // Step 3: If the optional argument targetStorage is omitted, set storage to the relevant
        // request response list.
        // Step 5: For each requestResponse of storage:
        self.list
            .iter()
            .filter(move |(cached_request, cached_response)| {
                // Step 5.1: Let cachedRequest be requestResponse’s request.
                // Step 5.2: Let cachedResponse be requestResponse’s response.
                // Step 5.3: If Request Matches Cached Item with requestQuery, cachedRequest,
                // cachedResponse, and options returns true, then add them to resultList.
                request.is_none_or(|query| {
                    request_matches_cached_item(
                        query,
                        cached_request,
                        &cached_response.response,
                        options,
                    )
                })
            })
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    /// The parallel steps.
    fn keys(
        &self,
        request: Option<&RequestBuilder>,
        options: &CacheQueryOptions,
    ) -> Vec<RequestBuilder> {
        // Step 5.1: Let requests be an empty list.
        // Step 5.2: If the optional argument request is omitted, then:
        // Step 5.2.1: For each requestResponse of the relevant request response list:
        // Step 5.2.1.1: Add requestResponse’s request to requests.
        // Step 5.3: Else:
        // Step 5.3.1: Let requestResponses be the result of running Query Cache with r and
        // options.
        // Step 5.3.2: For each requestResponse of requestResponses:
        // Step 5.3.2.1: Add requestResponse’s request to requests.
        self.query(request, options)
            .map(|(cached_request, _)| cached_request.clone())
            .collect()
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-matchall>
    /// The parallel steps.
    fn match_all(
        &self,
        request: Option<&RequestBuilder>,
        options: &CacheQueryOptions,
    ) -> Vec<CachedResponse> {
        // Step 5.1: Let responses be an empty list.
        // Step 5.2: If the optional argument request is omitted, then:
        // Step 5.2.1: For each requestResponse of the relevant request response list:
        // Step 5.2.1.1: Add a copy of requestResponse’s response to responses.
        // Step 5.3: Else:
        // Step 5.3.1: Let requestResponses be the result of running Query Cache with r and
        // options.
        // Step 5.3.2: For each requestResponse of requestResponses:
        // Step 5.3.2.1: Add a copy of requestResponse’s response to responses.
        self.query(request, options)
            .map(|(_, cached_response)| cached_response.clone())
            .collect()
    }

    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
    /// for operations of type "put".
    fn put(
        &mut self,
        entries: Vec<(RequestBuilder, CachedResponse)>,
    ) -> Result<(), CacheOperationError> {
        // Step 4: Try running the following substeps atomically:
        // Note: every exception these steps throw depends on the operations alone, so they are
        // all checked before cache changes, and cache never needs to be restored from a
        // backupCache (Step 2, Step 5).
        let defaults = CacheQueryOptions::default();
        // Step 3: Let addedItems be an empty list.
        // Step 4.2: For each operation in operations:
        for (index, (request, _)) in entries.iter().enumerate() {
            // Step 4.2.3: If the result of running Query Cache with operation’s request,
            // operation’s options, and addedItems is not empty, throw an "InvalidStateError"
            // DOMException.
            // Note: operation’s options is null for "put", which matches with the defaults.
            if entries[..index]
                .iter()
                .any(|(added_request, added_response)| {
                    request_matches_cached_item(
                        request,
                        added_request,
                        &added_response.response,
                        &defaults,
                    )
                })
            {
                return Err(CacheOperationError::InvalidState(
                    "Two of the requests to add match each other".into(),
                ));
            }
            // Step 4.2.6.3: If r’s url’s scheme is not one of "http" and "https", throw a
            // TypeError.
            // Step 4.2.6.4: If r’s method is not `GET`, throw a TypeError.
            if !matches!(request.url.scheme(), "http" | "https") || request.method != Method::GET {
                return Err(CacheOperationError::Type(
                    "Cache.put requires an HTTP(S) GET request".into(),
                ));
            }
        }
        for (request, response) in entries {
            // Step 4.2.6.6: Set requestResponses to the result of running Query Cache with
            // operation’s request.
            // Step 4.2.6.7: For each requestResponse of requestResponses:
            // Step 4.2.6.7.1: Remove the item whose value matches requestResponse from cache.
            self.list.retain(|(cached_request, cached_response)| {
                !request_matches_cached_item(
                    &request,
                    cached_request,
                    &cached_response.response,
                    &defaults,
                )
            });
            // Step 4.2.6.8: Append operation’s request/operation’s response to cache.
            // Step 4.2.6.10: Append operation’s request/operation’s response to addedItems.
            self.list.push((request, response));
        }
        Ok(())
    }

    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
    /// for one operation of type "delete". Returns whether it removed an entry.
    fn delete(&mut self, request: &RequestBuilder, options: &CacheQueryOptions) -> bool {
        let before = self.list.len();
        // Step 4.2.5.1: Set requestResponses to the result of running Query Cache with
        // operation’s request and operation’s options.
        // Step 4.2.5.2: For each requestResponse in requestResponses:
        // Step 4.2.5.2.1: Remove the item whose value matches requestResponse from cache.
        self.list.retain(|(cached_request, cached_response)| {
            !request_matches_cached_item(
                request,
                cached_request,
                &cached_response.response,
                options,
            )
        });
        self.list.len() != before
    }
}

struct PendingCacheOperation {
    cache: Arc<Mutex<RequestResponseList>>,
    operation: Option<CacheOperation>,
}

impl PendingCacheOperation {
    /// <https://w3c.github.io/ServiceWorker/#cache-interface>
    fn run(mut self) {
        let (callback, response) = match self.operation.take().unwrap() {
            CacheOperation::Keys {
                request,
                options,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#cache-keys>
                // Step 5: Run these substeps in parallel:
                let requests = self.cache.lock().keys(request.as_deref(), &options);
                (callback, CacheOperationResponse::KeysResult(Ok(requests)))
            },
            CacheOperation::MatchAll {
                request,
                options,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#cache-matchall>
                // Step 5: Run these substeps in parallel:
                let responses = self.cache.lock().match_all(request.as_deref(), &options);
                (
                    callback,
                    CacheOperationResponse::MatchAllResult(Ok(responses)),
                )
            },
            CacheOperation::Put { entries, callback } => {
                // <https://w3c.github.io/ServiceWorker/#cache-put>
                // Step 19.2.1: Let errorData be null.
                // Step 19.2.2: Invoke Batch Cache Operations with operations. If this throws an
                // exception, set errorData to the exception.
                // <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
                // Step 1: Let cache be the relevant request response list.
                let result = self.cache.lock().put(entries);
                (callback, CacheOperationResponse::PutResult(result))
            },
            CacheOperation::Delete {
                request,
                options,
                callback,
            } => {
                // <https://w3c.github.io/ServiceWorker/#cache-delete>
                // Step 10.2: Let requestResponses be the result of running Batch Cache
                // Operations with operations.
                let deleted = self.cache.lock().delete(&request, &options);
                (callback, CacheOperationResponse::DeleteResult(Ok(deleted)))
            },
        };
        if callback.send(response).is_err() {
            error!("Failed to send Cache operation response to script.");
        }
    }
}

impl Drop for PendingCacheOperation {
    /// <https://webidl.spec.whatwg.org/#operationerror>
    fn drop(&mut self) {
        let Some(operation) = self.operation.take() else {
            return;
        };
        let error = CacheOperationError::Operation("The cache storage thread has stopped".into());
        let (callback, response) = match operation {
            CacheOperation::Keys { callback, .. } => {
                (callback, CacheOperationResponse::KeysResult(Err(error)))
            },
            CacheOperation::MatchAll { callback, .. } => {
                (callback, CacheOperationResponse::MatchAllResult(Err(error)))
            },
            CacheOperation::Put { callback, .. } => {
                (callback, CacheOperationResponse::PutResult(Err(error)))
            },
            CacheOperation::Delete { callback, .. } => {
                (callback, CacheOperationResponse::DeleteResult(Err(error)))
            },
        };
        let _ = callback.send(response);
    }
}

/// <https://w3c.github.io/ServiceWorker/#dfn-request-response-list>, with the handle script
/// reaches it through.
struct Cache {
    handle: CacheHandle,
    list: Arc<Mutex<RequestResponseList>>,
}

pub struct MemCacheStorageEngine {
    /// “A name to cache map is an ordered map”
    /// <https://w3c.github.io/ServiceWorker/#dfn-name-to-cache-map>
    caches_by_origin: HashMap<ImmutableOrigin, IndexMap<String, Cache>>,
    operations: Sender<PendingCacheOperation>,
}

impl CacheStorageEngine for MemCacheStorageEngine {
    type Error = ();

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    /// The parallel steps.
    fn has_cache(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 2.1:For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, resolve promise with true and abort these steps.
        // Step 2.2: Resolve promise with false.
        // Note: promise resolved in the callback in CacheStorage.
        Ok(self
            .caches_by_origin
            .get(origin)
            .is_some_and(|caches| caches.contains_key(cache_name)))
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    /// The parallel steps.
    fn open_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: String,
        proxy_map: &StorageProxyMap,
    ) -> Result<CacheHandle, CacheStorageError<Self::Error>> {
        // Step 2.1: For each key → value of the relevant name to cache map:
        // Step 2.1.1: If cacheName matches key, then:
        if let Some(cache) = self
            .caches_by_origin
            .get(&origin)
            .and_then(|map| map.get(&cache_name))
        {
            // Step 2.1.1.1: Resolve promise with a new Cache object that represents value.
            // Note: promise resolved in script.
            // Step 2.1.1.2: Abort these steps.
            return Ok(cache.handle.clone());
        }

        // Step 2.2: Let cache be a new request response list.
        let list = Arc::new(Mutex::new(RequestResponseList { list: Vec::new() }));
        let operations = self.operations.clone();
        let cache_list = list.clone();
        let handle = CacheHandle::new(move |message| {
            let Ok(operation) = message else { return };
            let task = PendingCacheOperation {
                cache: cache_list.clone(),
                operation: Some(operation),
            };
            let _ = operations.send(task);
        })
        .map_err(|_| CacheStorageError::Internal(()))?;

        // Step 2.3: Set the relevant name to cache map[cacheName] to cache.
        // If this cache write operation failed due to exceeding the granted quota limit,
        // reject promise with a QuotaExceededError and abort these steps.
        // Note: there are no quota checks storage side at this point.
        let Ok(response) = proxy_map
            .handle
            .create_database(proxy_map.bottle_id, cache_name.clone())
            .recv()
        else {
            return Err(CacheStorageError::Internal(()));
        };
        if response.is_err() {
            return Err(CacheStorageError::Internal(()));
        }
        self.caches_by_origin.entry(origin).or_default().insert(
            cache_name,
            Cache {
                handle: handle.clone(),
                list,
            },
        );

        // Step 2.4: Resolve promise with a new Cache object that represents cache.
        // Note: promise resolved in script.
        Ok(handle)
    }

    fn cache_names(&self, origin: &ImmutableOrigin) -> Vec<String> {
        // Step 2.1: Let cacheKeys be the result of getting the keys of the relevant name to cache map.
        // Note: The items in the result ordered set are in the order that their corresponding entry
        // was added to the name to cache map.
        self.caches_by_origin
            .get(origin)
            .map(|caches| caches.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    /// The "running the algorithm specified in has" part, and the parallel steps.
    fn delete_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        proxy: &StorageProxyMap,
    ) -> Result<bool, CacheStorageError<Self::Error>> {
        // Step 1: Let promise be the result of running the algorithm specified in has(cacheName) method with cacheName.
        // Step 2: Return the result of reacting to promise with a fulfillment handler that,
        // when called with argument cacheExists,
        // performs the following substeps:
        // Note: skipping th promise here.

        // Step 2.1: If cacheExists is false, then:
        // Step 2.1.1: Return false.
        let Some(caches) = self.caches_by_origin.get_mut(&origin) else {
            return Ok(false);
        };

        // Step 2.3: Run the following substeps in parallel:
        // Step 2.3.1: Remove the relevant name to cache map[cacheName].
        let has = caches.shift_remove(cache_name).is_some();
        if caches.is_empty() {
            self.caches_by_origin.remove(&origin);
        }

        if has {
            let Ok(response) = proxy
                .handle
                .delete_database(proxy.bottle_id, cache_name.to_string())
                .recv()
            else {
                return Err(CacheStorageError::Internal(()));
            };
            if response.is_err() {
                return Err(CacheStorageError::Internal(()));
            }
        }

        // Step 2.3.2: Resolve cacheJobPromise with true.
        // Note: promise resolved in script.
        Ok(has)
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-match>
    /// The parallel steps, up to running match() of each cache.
    fn match_response(
        &self,
        origin: &ImmutableOrigin,
        cache_name: Option<&str>,
        request: &RequestBuilder,
        options: &CacheQueryOptions,
    ) -> Vec<CachedResponse> {
        let Some(caches) = self.caches_by_origin.get(origin) else {
            return Vec::new();
        };
        match cache_name {
            // Step 1: If options["cacheName"] exists, then:
            // Step 1.1.1: For each cacheName → cache of the relevant name to cache map:
            // Step 1.1.1.1: If options["cacheName"] matches cacheName, then:
            // Step 1.1.1.1.1: Resolve promise with the result of running the algorithm
            // specified in match(request, options) method of Cache interface with request and
            // options (providing a new Cache object representing cache).
            // Step 1.1.2: Resolve promise with undefined.
            Some(name) => caches
                .get(name)
                .map(|cache| cache.list.lock().match_all(Some(request), options))
                .unwrap_or_default(),
            // Step 2: Else:
            // Step 2.2.1: For each cacheName → cache of the relevant name to cache map:
            // Step 2.2.1.1: Set promise to the result of running the algorithm specified in
            // match(request, options) method of Cache interface with request and options.
            // Step 2.2.1.2: If the result of promise is not undefined, resolve with it.
            // Note: match() takes the first of the matched responses in script.
            None => caches
                .values()
                .map(|cache| cache.list.lock().match_all(Some(request), options))
                .find(|responses| !responses.is_empty())
                .unwrap_or_default(),
        }
    }
}

pub trait CacheStorageThreadFactory {
    fn new() -> Self;
}

impl CacheStorageThreadFactory for CacheStorageThreadHandle {
    /// <https://html.spec.whatwg.org/multipage/#starting-a-new-parallel-queue>
    fn new() -> CacheStorageThreadHandle {
        // Current memory-only implementation needs no tempdir or config dir.
        let (generic_sender, generic_receiver) = generic_channel::channel().unwrap();
        let sender_clone = generic_sender.clone();
        // Step 1: Let parallelQueue be a new parallel queue.
        let (operations_sender, operations_receiver) = unbounded();
        // Step 2: Run the following steps in parallel:
        thread::Builder::new()
            .name("CacheStorageThread".to_owned())
            .spawn(move || {
                let engine = MemCacheStorageEngine {
                    caches_by_origin: Default::default(),
                    operations: operations_sender,
                };
                let mut cache_storage_thread = CacheStorageThread::new(
                    sender_clone,
                    generic_receiver,
                    operations_receiver,
                    engine,
                );
                cache_storage_thread.start();
            })
            .expect("Thread spawning failed");

        CacheStorageThreadHandle::new(generic_sender)
    }
}

struct CacheStorageThread<E: CacheStorageEngine> {
    receiver: RoutedReceiver<CacheStorageThreadMessage>,
    operations: Receiver<PendingCacheOperation>,
    // Note: a sender to self might be required later for the storage engine.
    _sender: GenericSender<CacheStorageThreadMessage>,
    engine: E,
}

impl<E> CacheStorageThread<E>
where
    E: CacheStorageEngine,
{
    /// <https://html.spec.whatwg.org/multipage/#parallel-queue>
    pub fn new(
        _sender: GenericSender<CacheStorageThreadMessage>,
        receiver: GenericReceiver<CacheStorageThreadMessage>,
        operations: Receiver<PendingCacheOperation>,
        engine: E,
    ) -> CacheStorageThread<E> {
        CacheStorageThread {
            _sender,
            receiver: receiver.route_preserving_errors(),
            operations,
            engine,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#starting-a-new-parallel-queue>
    pub fn start(&mut self) {
        // Step 2.1: While true:
        loop {
            let message = select! {
                recv(self.receiver) -> message => match message {
                    Ok(Ok(message)) => message,
                    _ => return,
                },
                recv(self.operations) -> operation => {
                    let Ok(operation) = operation else { return };
                    // Step 2.1.2: If steps is not nothing, then run steps.
                    operation.run();
                    continue;
                },
            };
            match message {
                CacheStorageThreadMessage::HasCache {
                    cache_name,
                    callback,
                    proxy: _,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-has>
                    // Step 2: Run the following substeps in parallel:
                    let result = self.engine.has_cache(&origin, &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::HasCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for HasCache message.");
                    }
                },
                CacheStorageThreadMessage::OpenCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-open>
                    // Step 2: Run the following substeps in parallel:
                    let result = self.engine.open_cache(origin, cache_name, &proxy);
                    if callback
                        .send(CacheStorageThreadResponse::OpenCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for OpenCache message.");
                    }
                },
                CacheStorageThreadMessage::CacheNames { origin, callback } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-keys>
                    // Step 2: Run the following substeps in parallel:
                    let names = self.engine.cache_names(&origin);
                    if callback
                        .send(CacheStorageThreadResponse::CacheNames(names))
                        .is_err()
                    {
                        error!("Failed to send response to script for CacheNames message.");
                    }
                },
                CacheStorageThreadMessage::DeleteCache {
                    cache_name,
                    callback,
                    proxy,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-delete>
                    // Step 2.3: Run the following substeps in parallel:
                    let result = self
                        .engine
                        .delete_cache(origin.clone(), &cache_name, &proxy);
                    if callback
                        .send(CacheStorageThreadResponse::DeleteCacheResult(
                            result.map_err(|e| format!("{:?}", e)),
                        ))
                        .is_err()
                    {
                        error!("Failed to send response to script for DeleteCache message.");
                    }
                },
                CacheStorageThreadMessage::Match {
                    cache_name,
                    request,
                    options,
                    callback,
                    origin,
                } => {
                    // <https://w3c.github.io/ServiceWorker/#cache-storage-match>
                    // Step 1.1, Step 2.2: Run these substeps in parallel:
                    let responses = self.engine.match_response(
                        &origin,
                        cache_name.as_deref(),
                        &request,
                        &options,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::MatchResult(responses))
                        .is_err()
                    {
                        error!("Failed to send response to script for Match message.");
                    }
                },
                CacheStorageThreadMessage::Exit(sender) => {
                    let _ = sender.send(());
                    break;
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use http::header::{ACCEPT, HeaderValue, VARY};
    use http::{HeaderMap, Method};
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{Referrer, RequestBuilder};
    use net_traits::response::{Response, ResponseBody};
    use net_traits::{ResourceFetchTiming, ResourceTimingType};
    use servo_url::ServoUrl;
    use storage_traits::cache_storage::{CacheOperationError, CacheQueryOptions, CachedResponse};

    use super::RequestResponseList;

    fn request(url: &str) -> RequestBuilder {
        RequestBuilder::new(
            None,
            UrlWithBlobClaim::from_url_without_having_claimed_blob(ServoUrl::parse(url).unwrap()),
            Referrer::NoReferrer,
        )
    }

    fn response(url: &str, body: &str) -> CachedResponse {
        let response = Response::new(
            ServoUrl::parse(url).unwrap(),
            ResourceFetchTiming::new(ResourceTimingType::None),
        );
        *response.body.lock() = ResponseBody::Done(body.as_bytes().to_vec());
        CachedResponse {
            response,
            opaque_body: None,
        }
    }

    fn bodies(responses: Vec<CachedResponse>) -> Vec<String> {
        responses
            .into_iter()
            .map(|cached| match &*cached.response.body.lock() {
                ResponseBody::Done(bytes) => String::from_utf8(bytes.clone()).unwrap(),
                other => panic!("unexpected body {other:?}"),
            })
            .collect()
    }

    fn defaults() -> CacheQueryOptions {
        CacheQueryOptions::default()
    }

    #[test]
    fn put_replaces_the_entry_of_the_same_request() {
        let mut cache = RequestResponseList { list: Vec::new() };
        let a = "https://example.com/a";
        let b = "https://example.com/b";
        cache.put(vec![(request(a), response(a, "1"))]).unwrap();
        cache.put(vec![(request(b), response(b, "2"))]).unwrap();
        cache.put(vec![(request(a), response(a, "3"))]).unwrap();
        // The new entry for a goes to the end, after b.
        assert_eq!(bodies(cache.match_all(None, &defaults())), ["2", "3"]);
        assert_eq!(
            bodies(cache.match_all(Some(&request(a)), &defaults())),
            ["3"]
        );
        let keys: Vec<_> = cache
            .keys(None, &defaults())
            .into_iter()
            .map(|request| request.url.url().to_string())
            .collect();
        assert_eq!(keys, [b, a]);
    }

    #[test]
    fn queries_follow_the_options() {
        let mut cache = RequestResponseList { list: Vec::new() };
        let url = "https://example.com/a?x=1#f";
        cache.put(vec![(request(url), response(url, "1"))]).unwrap();

        // The fragment never counts; the query does unless ignoreSearch.
        let other_fragment = request("https://example.com/a?x=1#g");
        assert_eq!(cache.match_all(Some(&other_fragment), &defaults()).len(), 1);
        let other_query = request("https://example.com/a?x=2");
        assert!(cache.match_all(Some(&other_query), &defaults()).is_empty());
        let ignore_search = CacheQueryOptions {
            ignore_search: true,
            ..defaults()
        };
        assert_eq!(cache.match_all(Some(&other_query), &ignore_search).len(), 1);
    }

    #[test]
    fn vary_compares_the_named_request_headers() {
        let mut cache = RequestResponseList { list: Vec::new() };
        let url = "https://example.com/a";
        let mut stored = request(url);
        stored
            .headers
            .insert(ACCEPT, HeaderValue::from_static("text/html"));
        let mut cached = response(url, "html");
        cached
            .response
            .headers
            .insert(VARY, HeaderValue::from_static("Accept"));
        cache.put(vec![(stored, cached)]).unwrap();

        let mut json = request(url);
        json.headers
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
        assert!(cache.match_all(Some(&json), &defaults()).is_empty());
        let ignore_vary = CacheQueryOptions {
            ignore_vary: true,
            ..defaults()
        };
        assert_eq!(cache.match_all(Some(&json), &ignore_vary).len(), 1);

        let mut html = request(url);
        html.headers = HeaderMap::new();
        html.headers
            .insert(ACCEPT, HeaderValue::from_static("text/html"));
        assert_eq!(bodies(cache.match_all(Some(&html), &defaults())), ["html"]);
    }

    #[test]
    fn a_batch_that_throws_changes_nothing() {
        let mut cache = RequestResponseList { list: Vec::new() };
        let a = "https://example.com/a";
        cache.put(vec![(request(a), response(a, "kept"))]).unwrap();

        // Two operations for the same request: InvalidStateError.
        let b = "https://example.com/b";
        let duplicate = cache.put(vec![
            (request(b), response(b, "1")),
            (request(a), response(a, "2")),
            (request(b), response(b, "3")),
        ]);
        assert!(matches!(
            duplicate,
            Err(CacheOperationError::InvalidState(_))
        ));
        assert_eq!(bodies(cache.match_all(None, &defaults())), ["kept"]);

        // A request that is not a GET of http(s): TypeError.
        let post = request(a).method(Method::POST);
        let not_get = cache.put(vec![
            (request(b), response(b, "1")),
            (post, response(a, "2")),
        ]);
        assert!(matches!(not_get, Err(CacheOperationError::Type(_))));
        let file = "file:///tmp/a";
        let not_http = cache.put(vec![(request(file), response(file, "1"))]);
        assert!(matches!(not_http, Err(CacheOperationError::Type(_))));
        assert_eq!(bodies(cache.match_all(None, &defaults())), ["kept"]);
    }

    #[test]
    fn delete_tells_whether_it_removed_an_entry() {
        let mut cache = RequestResponseList { list: Vec::new() };
        let a = "https://example.com/a?v=1";
        let b = "https://example.com/a?v=2";
        cache
            .put(vec![
                (request(a), response(a, "1")),
                (request(b), response(b, "2")),
            ])
            .unwrap();
        assert!(!cache.delete(&request("https://example.com/c"), &defaults()));
        assert!(cache.delete(&request(a), &defaults()));
        assert!(!cache.delete(&request(a), &defaults()));
        assert_eq!(bodies(cache.match_all(None, &defaults())), ["2"]);
        // ignoreSearch removes every entry of the path.
        cache.put(vec![(request(a), response(a, "1"))]).unwrap();
        let ignore_search = CacheQueryOptions {
            ignore_search: true,
            ..defaults()
        };
        assert!(cache.delete(&request("https://example.com/a"), &ignore_search));
        assert!(cache.match_all(None, &defaults()).is_empty());
    }

    #[test]
    fn only_the_cached_request_method_is_checked_here() {
        let mut cache = RequestResponseList { list: Vec::new() };
        let a = "https://example.com/a";
        cache.put(vec![(request(a), response(a, "1"))]).unwrap();
        // The cached requests are all GET; Request Matches Cached Item checks the cached
        // request’s method, so a query with another method matches them.
        let head = request(a).method(Method::HEAD);
        assert_eq!(cache.match_all(Some(&head), &defaults()).len(), 1);
    }
}
