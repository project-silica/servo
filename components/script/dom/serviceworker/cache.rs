/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dom_struct::dom_struct;
use http::Method;
use js::context::JSContext;
use js::jsval::JSVal;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use net_traits::fetch::headers::get_decode_and_split_header_name;
use net_traits::request::{Origin, RequestBuilder};
use net_traits::response::{
    CrossOriginResourcePolicy, ForNavigation, ResponseBody, ResponseType,
    cross_origin_resource_policy_check,
};
use script_bindings::conversions::root_from_handlevalue;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};
use servo_base::generic_channel::GenericCallback;
use storage_traits::cache_storage::{
    CacheHandle, CacheOperation, CacheOperationError, CacheOperationResponse,
    CacheQueryOptions as StorageQueryOptions, CachedResponse,
};

use crate::dom::abortsignal::AbortSignal;
use crate::dom::bindings::codegen::Bindings::CacheBinding::CacheMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestInit;
use crate::dom::bindings::codegen::Bindings::ResponseBinding::{
    ResponseMethods, ResponseType as DOMResponseType,
};
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::CacheQueryOptions;
use crate::dom::bindings::codegen::UnionTypes::RequestOrUSVString;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::TrustedPromise;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::utils::to_frozen_array;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::wait_for_all;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::{Promise, RootedPromise, TracedPromise};
use crate::fetch::body::BodyMixin;
use crate::fetch::fetch::Fetch;
use crate::realms::enter_auto_realm;

/// The request a cache operation looks for, from its optional `request` argument.
pub(crate) enum CacheQuery {
    /// The argument was omitted: every entry.
    All,
    Request(RequestBuilder),
    /// The request can match no entry: its method is not `GET` and `ignoreMethod` is false.
    Nothing,
}

/// How the result of a cache operation settles its promise.
type Settle = fn(&mut JSContext, &RootedPromise, CacheOperationResponse);

/// Batch Cache Operations with operations of type "put", which runs once the body of each
/// response is read.
/// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
struct PutBatch {
    handle: CacheHandle,
    entries: RefCell<Vec<(RequestBuilder, CachedResponse)>>,
    unread: Cell<usize>,
    failed: Cell<bool>,
    promise: RootedPromise,
}

impl PutBatch {
    /// <https://w3c.github.io/ServiceWorker/#cache-put>
    /// Step 11.3: Set bodyReadPromise to the result of reading all bytes from reader.
    fn body_read(&self, cx: &mut JSContext, index: usize, bytes: Vec<u8>) {
        *self.entries.borrow()[index]
            .1
            .response
            .actual_response()
            .body
            .lock() = ResponseBody::Done(bytes);
        self.unread.set(self.unread.get() - 1);
        if self.unread.get() == 0 && !self.failed.get() {
            self.send(cx);
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-put>
    /// The rejection of bodyReadPromise.
    fn body_failed(&self, cx: &mut JSContext, reason: HandleValue) {
        if !self.failed.replace(true) {
            self.promise.reject_native(cx, &reason);
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-put>
    /// Step 19: Return the result of the fulfillment of bodyReadPromise:
    fn send(&self, cx: &mut JSContext) {
        let Some(callback) = Cache::response_callback(cx, &self.promise, Cache::handle_response)
        else {
            return;
        };
        // Step 19.2: Run these steps in parallel:
        // Step 19.2.2: Invoke Batch Cache Operations with operations. If this throws an
        // exception, set errorData to the exception.
        let entries = self.entries.take();
        if self
            .handle
            .send(CacheOperation::Put { entries, callback })
            .is_err()
        {
            self.promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_owned())),
            );
        }
    }
}

/// The steps <https://w3c.github.io/ServiceWorker/#cache-addAll> runs with the response of
/// each fetch.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct AddAllResponseHandler {
    response_promise: TracedPromise,
    /// The signal of every fetch of this addAll(), which aborts them all.
    signal: Dom<AbortSignal>,
}

impl Callback for AddAllResponseHandler {
    /// <https://w3c.github.io/ServiceWorker/#cache-addAll>
    /// Step 5.7: processResponse.
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let Ok(response) = root_from_handlevalue::<Response>(cx, value) else {
            self.response_promise
                .reject_error(cx, Error::Type(c"fetch() gave no Response".to_owned()));
            return;
        };
        // Step 5.7.1: If response’s type is "error", or response’s status is not an ok
        // status or is 206, reject responsePromise with a TypeError.
        if response.Type() == DOMResponseType::Error || !response.Ok() || response.Status() == 206 {
            self.response_promise.reject_error(
                cx,
                Error::Type(c"Cache.addAll needs a complete response with an ok status".to_owned()),
            );
            return;
        }
        // Step 5.7.2: Else if response’s header list contains a header named `Vary`, then:
        // Step 5.7.2.1: Let fieldValues be the list containing the elements corresponding to
        // the field-values of the Vary header.
        // Step 5.7.2.2: For each fieldValue of fieldValues:
        // Step 5.7.2.2.1: If fieldValue matches "*", then:
        if get_decode_and_split_header_name("vary", &response.Headers(cx).get_headers_list())
            .is_some_and(|fields| fields.iter().any(|field| field == "*"))
        {
            // Step 5.7.2.2.1.1: Reject responsePromise with a TypeError.
            self.response_promise.reject_error(
                cx,
                Error::Type(c"Cannot cache a response with Vary: *".to_owned()),
            );
            // Step 5.7.2.2.1.2: For each fetchController of fetchControllers, abort
            // fetchController.
            rooted!(&in(cx) let reason = js::jsval::UndefinedValue());
            self.signal.signal_abort(cx, reason.handle());
            return;
        }
        // Step 5.8: processResponseEndOfBody: resolve responsePromise with response.
        // Note: the body is read when the responses are put, which fails if it is aborted.
        self.response_promise.resolve_native(cx, &response);
    }
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct RejectionHandler(TracedPromise);

impl Callback for RejectionHandler {
    /// <https://webidl.spec.whatwg.org/#reject>
    fn callback(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        // Step 1: Perform ! Call(p.[[Reject]], undefined, « r »).
        self.0.reject_native(cx, &reason);
    }
}

/// <https://w3c.github.io/ServiceWorker/#cache>
#[dom_struct]
pub(crate) struct Cache {
    reflector_: Reflector,

    /// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
    #[no_trace]
    handle: CacheHandle,
}

impl Cache {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        handle: CacheHandle,
    ) -> DomRoot<Cache> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                handle,
            }),
            global,
        )
    }

    /// The steps of keys(), matchAll() and delete() that turn their `request` argument into
    /// the request to look for.
    pub(crate) fn query(
        cx: &mut JSContext,
        global: &GlobalScope,
        request: Option<RequestOrUSVString>,
        ignore_method: bool,
    ) -> Result<CacheQuery, Error> {
        // Step 1: Let r be null.
        // Step 2: If the optional argument request is not omitted, then:
        match request {
            None => Ok(CacheQuery::All),
            // Step 2.1: If request is a Request object, then:
            Some(RequestOrUSVString::Request(request)) => {
                // Step 2.1.1: Set r to request’s request.
                // Step 2.1.2: If r’s method is not `GET` and options.ignoreMethod is false,
                // return a promise resolved with an empty array (false for delete()).
                if request.request().method != Method::GET && !ignore_method {
                    return Ok(CacheQuery::Nothing);
                }
                Ok(CacheQuery::Request(request.for_cache(cx)))
            },
            // Step 2.2: Else if request is a string, then:
            // Step 2.2.1: Set r to the associated request of the result of invoking the
            // initial value of Request as constructor with request as its argument. If this
            // throws an exception, return a promise rejected with that exception.
            Some(input) => {
                Request::constructor(cx, global, None, input, &RequestInit::empty(), None)
                    .map(|request| CacheQuery::Request(request.for_cache(cx)))
            },
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-interface>
    fn response_callback(
        cx: &mut JSContext,
        promise: &RootedPromise,
        settle: Settle,
    ) -> Option<GenericCallback<CacheOperationResponse>> {
        let task_source = promise
            .global()
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let mut trusted = Some(TrustedPromise::new(promise));
        let callback = GenericCallback::new(move |message| {
            let Some(promise) = trusted.take() else {
                return;
            };
            // <https://w3c.github.io/ServiceWorker/#cache-put>
            // Step 19.2.3: Queue a task, on cacheJobPromise’s relevant settings object’s
            // responsible event loop using the DOM manipulation task source, to perform the
            // following substeps:
            // <https://w3c.github.io/ServiceWorker/#cache-keys>
            // Step 5.4: Queue a task,
            // on promise’s relevant settings object’s responsible event loop using the DOM manipulation task source,
            // to perform the following steps:
            task_source.queue(task!(settle_cache_operation: move |cx| {
                // Note: we are inside the task.
                let promise = promise.root(cx);
                match message {
                    Ok(response) => settle(cx, &promise, response),
                    Err(error) => promise.reject_error(cx, Error::Operation(Some(error.to_string()))),
                }
            }));
        });
        match callback {
            Ok(callback) => Some(callback),
            Err(error) => {
                promise.reject_error(cx, Error::Operation(Some(error.to_string())));
                None
            },
        }
    }

    /// Run a cache operation in parallel, made with the callback that settles `promise`.
    fn run(
        &self,
        cx: &mut JSContext,
        promise: &RootedPromise,
        settle: Settle,
        operation: impl FnOnce(GenericCallback<CacheOperationResponse>) -> CacheOperation,
    ) {
        let Some(callback) = Self::response_callback(cx, promise, settle) else {
            return;
        };
        if self.handle.send(operation(callback)).is_err() {
            promise.reject_error(
                cx,
                Error::Operation(Some("Could not run the parallel steps.".to_owned())),
            );
        }
    }

    /// The exception the parallel steps threw, in the realm of the promise.
    fn error(error: CacheOperationError) -> Error {
        match error {
            CacheOperationError::Type(message) => Error::Type(
                std::ffi::CString::new(message)
                    .unwrap_or_else(|_| c"Cache operation failed".to_owned()),
            ),
            CacheOperationError::InvalidState(message) => Error::InvalidState(Some(message)),
            CacheOperationError::Operation(message) => Error::Operation(Some(message)),
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-interface>
    fn handle_response(
        cx: &mut JSContext,
        promise: &RootedPromise,
        response: CacheOperationResponse,
    ) {
        match response {
            // <https://w3c.github.io/ServiceWorker/#cache-put>
            // Step 19.2.3.1: If errorData is null, resolve cacheJobPromise with undefined.
            CacheOperationResponse::PutResult(Ok(())) => promise.resolve_native(cx, &()),
            CacheOperationResponse::KeysResult(Ok(requests)) => {
                Self::resolve_keys(cx, promise, requests)
            },
            CacheOperationResponse::MatchAllResult(Ok(responses)) => {
                Self::resolve_responses(cx, promise, responses, false)
            },
            // <https://w3c.github.io/ServiceWorker/#cache-delete>
            // Step 10.3.1: If errorData is null, then:
            // Step 10.3.1.1: If requestResponses is not empty, resolve cacheJobPromise with
            // true.
            // Step 10.3.1.2: Else, resolve cacheJobPromise with false.
            CacheOperationResponse::DeleteResult(Ok(deleted)) => {
                promise.resolve_native(cx, &deleted)
            },
            // <https://w3c.github.io/ServiceWorker/#cache-put>
            // Step 19.2.3.2: Else, reject cacheJobPromise with a new exception with errorData, in
            // realm.
            CacheOperationResponse::PutResult(Err(error)) |
            CacheOperationResponse::KeysResult(Err(error)) |
            CacheOperationResponse::MatchAllResult(Err(error)) |
            CacheOperationResponse::DeleteResult(Err(error)) => {
                promise.reject_error(cx, Self::error(error));
            },
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-match>
    fn handle_match_response(
        cx: &mut JSContext,
        promise: &RootedPromise,
        response: CacheOperationResponse,
    ) {
        match response {
            CacheOperationResponse::MatchAllResult(Ok(responses)) => {
                Self::resolve_responses(cx, promise, responses, true)
            },
            other => Self::handle_response(cx, promise, other),
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    fn resolve_keys(cx: &mut JSContext, promise: &RootedPromise, requests: Vec<RequestBuilder>) {
        let global = promise.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();

        // Step 5.4.1: Let requestList be a list.
        // Step 5.4.2: For each request of requests:
        // Step 5.4.2.1: Add a new Request object associated with request
        // and a new associated Headers object whose guard is "immutable" to requestList.
        let request_list: Vec<_> = requests
            .into_iter()
            .map(|request| Request::from_cache(cx, &global, request))
            .collect();

        // Step 5.4.3: Resolve promise with a frozen array created from requestList, in realm.
        rooted!(&in(cx) let mut array: JSVal);
        to_frozen_array(cx, &request_list, array.handle_mut());
        promise.resolve(cx, array.handle());
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-matchall>
    /// Step 5.5, the task that settles promise; and, with `first`, the steps of
    /// <https://w3c.github.io/ServiceWorker/#cache-match> that settle its promise with
    /// the result.
    pub(crate) fn resolve_responses(
        cx: &mut JSContext,
        promise: &RootedPromise,
        responses: Vec<CachedResponse>,
        first: bool,
    ) {
        let global = promise.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();

        // Step 5.5.1: Let responseList be a list.
        // Step 5.5.2: For each response of responses:
        let client = global.request_client(None);
        let origin = Origin::Origin(global.origin().immutable().clone());
        let mut response_list = Vec::with_capacity(responses.len());
        for response in responses {
            // Step 5.5.2.1: If response’s type is "opaque" and cross-origin resource policy
            // check with promise’s relevant settings object’s origin, promise’s relevant
            // settings object, "", and response’s internal response returns blocked, then
            // reject promise with a TypeError and abort these steps.
            if response.response.response_type == ResponseType::Opaque &&
                cross_origin_resource_policy_check(
                    &origin,
                    &client,
                    response.response.actual_response(),
                    ForNavigation::No,
                ) == CrossOriginResourcePolicy::Blocked
            {
                promise.reject_error(
                    cx,
                    Error::Type(c"The cross-origin resource policy blocks the response".to_owned()),
                );
                return;
            }
            // Step 5.5.2.2: Add a new Response object associated with response and a new
            // associated Headers object whose guard is "immutable" to responseList.
            match Response::from_cache(cx, &global, response) {
                Ok(response) => response_list.push(response),
                Err(error) => {
                    promise.reject_error(cx, error);
                    return;
                },
            }
        }

        if first {
            // <https://w3c.github.io/ServiceWorker/#cache-match>
            // Step 2.4: Else if p resolves with an array, responses, then:
            // Step 2.4.1: If responses is an empty array, then resolve promise with undefined.
            // Step 2.4.2: Else: resolve promise with the first element of responses.
            match response_list.first() {
                Some(response) => promise.resolve_native(cx, response),
                None => promise.resolve_native(cx, &()),
            }
            return;
        }

        // Step 5.5.3: Resolve promise with a frozen array created from responseList, in realm.
        rooted!(&in(cx) let mut array: JSVal);
        to_frozen_array(cx, &response_list, array.handle_mut());
        promise.resolve(cx, array.handle());
    }

    /// Batch Cache Operations with a "put" operation for each request and response, once the
    /// body of each response is read, which settles `promise`.
    /// <https://w3c.github.io/ServiceWorker/#cache-put> Steps 9 to 19, for each response.
    fn put_all(
        cx: &mut JSContext,
        handle: &CacheHandle,
        promise: &RootedPromise,
        items: Vec<(RequestBuilder, DomRoot<Response>)>,
    ) {
        let mut entries = Vec::with_capacity(items.len());
        let mut readers = Vec::new();
        for (index, (request, response)) in items.into_iter().enumerate() {
            // Step 9: Let clonedResponse be a clone of innerResponse.
            let (snapshot, opaque_body) = match response.for_cache(cx) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    promise.reject_error(cx, error);
                    return;
                },
            };
            // Step 11: If innerResponse’s body is non-null, run these substeps:
            // Step 11.1: Let stream be innerResponse’s body’s stream.
            if let Some(stream) = response.body() {
                // Step 11.2: Let reader be the result of getting a reader for stream.
                match stream.acquire_default_reader(cx) {
                    Ok(reader) => readers.push((index, reader)),
                    Err(error) => {
                        promise.reject_error(cx, error);
                        return;
                    },
                }
            }
            // TODO: Read the internal response body for opaque responses.
            // <https://github.com/w3c/ServiceWorker/issues/1617>
            // Step 10: Let bodyReadPromise be a promise resolved with undefined.
            // Step 13: Let operation be a cache batch operation.
            // Step 14: Set operation’s type to "put".
            // Step 15: Set operation’s request to innerRequest.
            // Step 16: Set operation’s response to clonedResponse.
            // Step 17: Append operation to operations.
            entries.push((
                request,
                CachedResponse {
                    response: snapshot,
                    opaque_body,
                },
            ));
        }

        let batch = Rc::new(PutBatch {
            handle: handle.clone(),
            entries: RefCell::new(entries),
            unread: Cell::new(readers.len()),
            failed: Cell::new(false),
            promise: promise.clone(),
        });
        if readers.is_empty() {
            batch.send(cx);
            return;
        }
        for (index, reader) in readers {
            let on_read = batch.clone();
            let on_error = batch.clone();
            // Step 11.3: Set bodyReadPromise to the result of reading all bytes from reader.
            // Note: the bytes read are the body of the cached response, the clone of
            // innerResponse.
            reader.read_all_bytes(
                cx,
                Rc::new(move |cx, bytes| on_read.body_read(cx, index, bytes)),
                Rc::new(move |cx, reason| on_error.body_failed(cx, reason)),
            );
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-addAll>
    fn add_all(&self, cx: &mut JSContext, requests: Vec<RequestOrUSVString>) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1: Let responsePromises be an empty list.
        // Step 2: Let requestList be an empty list.
        let mut request_list = Vec::with_capacity(requests.len());
        // Step 3: For each request whose type is Request in requests:
        for request in requests {
            // Step 3.1: Let r be request’s request.
            let request = match request {
                RequestOrUSVString::Request(request) => request,
                // Note: strings are turned into requests here, as Step 5.1 does.
                input => {
                    match Request::constructor(
                        cx,
                        &global,
                        None,
                        input,
                        &RequestInit::empty(),
                        None,
                    ) {
                        Ok(request) => request,
                        Err(error) => {
                            promise.reject_error(cx, error);
                            return promise;
                        },
                    }
                },
            };
            // Step 3.2: If r’s method is not `GET`, return a promise rejected with a TypeError.
            // Step 5.2: If r’s url’s scheme is not one of "http" and "https", then return a
            // promise rejected with a TypeError.
            if !matches!(request.request().url().scheme(), "http" | "https") ||
                request.request().method != Method::GET
            {
                promise.reject_error(
                    cx,
                    Error::Type(c"Cache.addAll requires HTTP(S) GET requests".to_owned()),
                );
                return promise;
            }
            request_list.push(request);
        }

        // Step 4: Let fetchControllers be a list of fetch controllers.
        // Note: one signal aborts all the fetches.
        let signal = AbortSignal::new_with_proto(cx, &global, None);
        let mut init = RequestInit::empty();
        init.signal = Some(Some(Dom::from_ref(&*signal)));

        let mut realm = enter_auto_realm(cx, &*global);
        let cx = &mut realm.current_realm();
        // Step 5: For each request in requests:
        let mut response_promises = Vec::with_capacity(request_list.len());
        let mut requests = Vec::with_capacity(request_list.len());
        for request in request_list {
            // Step 5.4: Set r’s initiator to "fetch" and destination to "subresource".
            // Note: neither is a value of request’s initiator or destination now; fetch()
            // gives them the values every fetch() of a script has.
            // Step 5.5: Add r to requestList.
            requests.push(request.for_cache(cx));
            // Step 5.6: Let responsePromise be a new promise.
            let response_promise = Promise::new_in_realm(cx);
            // Step 5.7: Run the following substeps in parallel:
            // Step 5.7.1: Append the result of fetching r.
            let fetched = Fetch(&global, RequestOrUSVString::Request(request), &init, cx);
            let handler = PromiseNativeHandler::new(
                cx,
                &global,
                Some(Box::new(AddAllResponseHandler {
                    response_promise: response_promise.to_traced(),
                    signal: Dom::from_ref(&*signal),
                })),
                Some(Box::new(RejectionHandler(response_promise.to_traced()))),
            );
            fetched.append_native_handler(cx, &handler);
            // Step 5.9: Add responsePromise to responsePromises.
            response_promises.push(response_promise);
        }

        // Step 6: Let p be the result of getting a promise to wait for all of
        // responsePromises.
        // Step 7: Return the result of reacting to p with a fulfillment handler that, when
        // called with argument responses, performs the following substeps:
        let handle = self.handle.clone();
        let result = promise.clone();
        let failure = promise.clone();
        wait_for_all(
            cx,
            &global,
            response_promises,
            Rc::new(move |cx, responses| {
                let mut items = Vec::with_capacity(responses.len());
                // Step 7.1: Let operations be an empty list.
                // Step 7.2: Let index be zero.
                // Step 7.3: For each response in responses:
                for (request, response) in requests.iter().zip(responses) {
                    let Ok(response) = root_from_handlevalue::<Response>(cx, response) else {
                        result
                            .reject_error(cx, Error::Type(c"fetch() gave no Response".to_owned()));
                        return;
                    };
                    // Step 7.3.1 - 7.3.5: a cache batch operation of type "put" with
                    // requestList[index] and response.
                    items.push((request.clone(), response));
                }
                // Step 7.5: Let cacheJobPromise be a new promise.
                // Step 7.6: Run the following substeps in parallel: Batch Cache Operations
                // with operations.
                Self::put_all(cx, &handle, &result, items);
            }),
            Rc::new(move |cx, reason| failure.reject_native(cx, &reason)),
        );
        promise
    }
}

impl CacheMethods<crate::DomTypeHolder> for Cache {
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    fn Match(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        // Step 1: Let promise be a new promise.
        // Step 2: Run these substeps in parallel:
        // Step 2.1: Let p be the result of running the algorithm specified in matchAll(request,
        // options) method with request and options.
        // Note: matchAll()’s steps run with the steps that settle match()’s promise.
        self.match_all(cx, Some(request), options, Self::handle_match_response)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    fn MatchAll(
        &self,
        cx: &mut JSContext,
        request: Option<RequestOrUSVString>,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        self.match_all(cx, request, options, Self::handle_response)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-add>
    fn Add(&self, cx: &mut JSContext, request: RequestOrUSVString) -> RootedPromise {
        // Step 1: Let requests be an array containing only request.
        // Step 2: Let responseArrayPromise be the result of running the algorithm specified in
        // addAll(requests) passing requests as the argument.
        // Step 3: Return the result of reacting to responseArrayPromise with a fulfillment
        // handler that returns undefined.
        // Note: addAll() settles its promise with undefined.
        self.add_all(cx, vec![request])
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-addall>
    fn AddAll(&self, cx: &mut JSContext, requests: Vec<RequestOrUSVString>) -> RootedPromise {
        self.add_all(cx, requests)
    }

    /// <https://w3c.github.io/ServiceWorker/#cache-put>
    fn Put(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        response: &Response,
    ) -> RootedPromise {
        // Step 18: Let realm be this’s relevant realm.
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1: Let innerRequest be null.
        let request = match request {
            // Step 2: If request is a Request object, then set innerRequest to request’s request.
            RequestOrUSVString::Request(request) => request,
            // Step 3: Else:
            input => {
                // Step 3.1: Let requestObj be the result of invoking Request’s constructor with
                // request as its argument. If this throws an exception, return a promise rejected
                // with exception.
                match Request::constructor(cx, &global, None, input, &RequestInit::empty(), None) {
                    // Step 3.2: Set innerRequest to requestObj’s request.
                    Ok(request) => request,
                    Err(error) => {
                        promise.reject_error(cx, error);
                        return promise;
                    },
                }
            },
        };
        // Step 4: If innerRequest’s url’s scheme is not one of "http" and "https", or
        // innerRequest’s method is not `GET`, return a promise rejected with a TypeError.
        if !matches!(request.request().url().scheme(), "http" | "https") ||
            request.request().method != Method::GET
        {
            promise.reject_error(
                cx,
                Error::Type(c"Cache.put requires an HTTP(S) GET request".to_owned()),
            );
            return promise;
        }
        // Step 5: Let innerResponse be response’s response.
        // Step 6: If innerResponse’s status is 206, return a promise rejected with a TypeError.
        if response.Status() == 206 {
            promise.reject_error(
                cx,
                Error::Type(c"Cannot cache a partial response".to_owned()),
            );
            return promise;
        }
        // Step 7: If innerResponse’s header list contains a header named `Vary`, then:
        // Step 7.1: Let fieldValues be the list containing the items corresponding to the Vary
        // header’s field-values.
        // Step 7.2: For each fieldValue in fieldValues:
        // Step 7.2.1: If fieldValue matches "*", return a promise rejected with a TypeError.
        if get_decode_and_split_header_name("vary", &response.Headers(cx).get_headers_list())
            .is_some_and(|fields| fields.iter().any(|field| field == "*"))
        {
            promise.reject_error(
                cx,
                Error::Type(c"Cannot cache a response with Vary: *".to_owned()),
            );
            return promise;
        }
        // Step 8: If innerResponse’s body is disturbed or locked, return a promise rejected with a
        // TypeError.
        if response.is_unusable() {
            promise.reject_error(
                cx,
                Error::Type(c"Response body is disturbed or locked".to_owned()),
            );
            return promise;
        }

        // Steps 9 - 19.
        let request = request.for_cache(cx);
        Self::put_all(
            cx,
            &self.handle,
            &promise,
            vec![(request, DomRoot::from_ref(response))],
        );
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    fn Delete(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        // Step 1: Let r be null.
        // Step 2: If request is a Request object, then:
        // Step 2.1: Set r to request’s request.
        // Step 2.2: If r’s method is not `GET` and options.ignoreMethod is false, return a
        // promise resolved with false.
        // Step 3: Else if request is a string, then:
        // Step 3.1: Set r to the associated request of the result of invoking the initial
        // value of Request as constructor with request as its argument. If this throws an
        // exception, return a promise rejected with that exception.
        let request = match Self::query(cx, &global, Some(request), options.ignoreMethod) {
            Ok(CacheQuery::Request(request)) => request,
            Ok(CacheQuery::All | CacheQuery::Nothing) => {
                promise.resolve_native(cx, &false);
                return promise;
            },
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 4: Let operations be an empty list.
        // Step 5: Let operation be a cache batch operation.
        // Step 6: Set operation’s type to "delete".
        // Step 7: Set operation’s request to r.
        // Step 8: Set operation’s options to options.
        // Step 9: Append operation to operations.
        // Step 10: Run the following substeps in parallel:
        let options = storage_options(options);
        self.run(cx, &promise, Self::handle_response, |callback| {
            CacheOperation::Delete {
                request: Box::new(request),
                options,
                callback,
            }
        });
        // Step 11: Return cacheJobPromise.
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    fn Keys(
        &self,
        cx: &mut JSContext,
        request: Option<RequestOrUSVString>,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        // Step 3: Let realm be this’s relevant realm.
        // Note: the global is used as the realm; step re-ordered to make it available in Step 2.
        let global = self.global();

        // Step 4: Let promise be a new promise.
        // Note: step re-ordered to make it available in Step 2.
        let promise = Promise::new(cx, &global);

        // Step 1: Let r be null.
        // Step 2: If the optional argument request is not omitted, then:
        let request = match Self::query(cx, &global, request, options.ignoreMethod) {
            Ok(CacheQuery::All) => None,
            Ok(CacheQuery::Request(request)) => Some(Box::new(request)),
            // Step 2.1.2: If r’s method is not `GET` and options.ignoreMethod is false, return
            // a promise resolved with an empty array.
            Ok(CacheQuery::Nothing) => {
                Self::resolve_keys(cx, &promise, Vec::new());
                return promise;
            },
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 5: Run these substeps in parallel:
        let options = storage_options(options);
        self.run(cx, &promise, Self::handle_response, |callback| {
            CacheOperation::Keys {
                request,
                options,
                callback,
            }
        });

        // Step 6: Return promise.
        promise
    }
}

impl Cache {
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>, settling its promise with
    /// `settle`.
    fn match_all(
        &self,
        cx: &mut JSContext,
        request: Option<RequestOrUSVString>,
        options: &CacheQueryOptions,
        settle: Settle,
    ) -> RootedPromise {
        // Step 3: Let realm be this’s relevant realm.
        let global = self.global();
        // Step 4: Let promise be a new promise.
        let promise = Promise::new(cx, &global);

        // Step 1: Let r be null.
        // Step 2: If the optional argument request is not omitted, then:
        let request = match Self::query(cx, &global, request, options.ignoreMethod) {
            Ok(CacheQuery::All) => None,
            Ok(CacheQuery::Request(request)) => Some(Box::new(request)),
            // Step 2.1.2: If r’s method is not `GET` and options.ignoreMethod is false, return
            // a promise resolved with an empty array.
            Ok(CacheQuery::Nothing) => {
                settle(
                    cx,
                    &promise,
                    CacheOperationResponse::MatchAllResult(Ok(Vec::new())),
                );
                return promise;
            },
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };

        // Step 5: Run these substeps in parallel:
        let options = storage_options(options);
        self.run(cx, &promise, settle, |callback| CacheOperation::MatchAll {
            request,
            options,
            callback,
        });

        // Step 6: Return promise.
        promise
    }
}

/// <https://w3c.github.io/ServiceWorker/#dictdef-cachequeryoptions>
pub(crate) fn storage_options(options: &CacheQueryOptions) -> StorageQueryOptions {
    StorageQueryOptions {
        ignore_method: options.ignoreMethod,
        ignore_search: options.ignoreSearch,
        ignore_vary: options.ignoreVary,
    }
}
