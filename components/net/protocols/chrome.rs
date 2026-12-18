/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::future::{Future, ready};
use std::io;
use std::pin::Pin;

use base64::Engine as _;
use base64::engine::general_purpose;
use headers::{ContentType, HeaderMapExt};
use ipc_channel::ipc;
use log::warn;
use net_traits::http_status::HttpStatus;
use net_traits::request::{BodyChunkRequest, BodyChunkResponse, Request};
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTiming};
use rustls_pki_types::CertificateDer;

use crate::fetch::methods::{DoneChannel, FetchContext};
use crate::protocols::ProtocolHandler;

/// The browser's own `chrome:` URLs, which its user interface pages use to
/// ask it for privileged operations. They never reach the network.
#[derive(Default)]
pub struct ChromeProtocolHandler {}

impl ProtocolHandler for ChromeProtocolHandler {
    fn load(
        &self,
        request: &mut Request,
        _done_chan: &mut DoneChannel,
        context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let url = request.current_url();
        let response = if url.path() == "allowcert" {
            if let Err(error) = handle_allowcert_request(request, context) {
                warn!("Could not handle allowcert request: {error}");
            }
            let mut response = Response::new(url, ResourceFetchTiming::new(request.timing_type()));
            response
                .headers
                .typed_insert(ContentType::from(mime::TEXT_HTML_UTF_8));
            *response.body.lock() = ResponseBody::Done(vec![]);
            response.status = HttpStatus::default();
            response
        } else {
            Response::network_error(NetworkError::UnsupportedScheme)
        };
        Box::pin(ready(response))
    }

    /// The certificate error page, a document of the https origin that
    /// failed, asks with `XMLHttpRequest`, whose requests are CORS requests.
    fn is_fetchable(&self) -> bool {
        true
    }

    /// Requests from secure pages are not mixed content: they stay in the browser.
    fn is_secure(&self) -> bool {
        true
    }
}

/// Handle a request from the user interface to ignore validation errors for a certificate.
fn handle_allowcert_request(request: &mut Request, context: &FetchContext) -> io::Result<()> {
    let error = |string| Err(io::Error::other(string));

    let body = match request.body.as_mut() {
        Some(body) => body,
        None => return error("No body found"),
    };

    let stream = body.clone_stream();
    let mut stream = stream.lock();
    let (body_chan, body_port) = ipc::channel().unwrap();
    let Some(chunk_requester) = stream.as_mut() else {
        log::error!(
            "Could not connect to the request body stream because it has already been closed."
        );
        return Err(std::io::Error::other("Could not send BodyChunkRequest"));
    };
    chunk_requester
        .send(BodyChunkRequest::Connect(body_chan))
        .map_err(|error| {
            log::error!(
                "Could not connect to the request body stream because it has already been closed: {error}"
            );
            std::io::Error::other("Could not connect to request body stream")
        })?;
    chunk_requester
        .send(BodyChunkRequest::Chunk)
        .map_err(|error| {
            log::error!(
                "Could not request the first request body chunk because the body stream has already been closed: {error}"
            );
            std::io::Error::other("Could not request request body chunk")
        })?;
    let body_bytes = match body_port.recv().ok() {
        Some(BodyChunkResponse::Chunk(bytes)) => bytes,
        _ => return error("Certificate not sent in a single chunk"),
    };

    let split_idx = match body_bytes.iter().position(|b| *b == b'&') {
        Some(split_idx) => split_idx,
        None => return error("Could not find ampersand in data"),
    };
    let (secret, cert_base64) = body_bytes.split_at(split_idx);

    let secret = str::from_utf8(secret).ok().and_then(|s| s.parse().ok());
    if secret != Some(*net_traits::PRIVILEGED_SECRET) {
        return error("Invalid secret sent. Ignoring request");
    }

    let cert_bytes = match general_purpose::STANDARD_NO_PAD.decode(&cert_base64[1..]) {
        Ok(bytes) => bytes,
        Err(_) => return error("Could not decode certificate base64"),
    };

    context
        .state
        .override_manager
        .add_override(&CertificateDer::from_slice(&cert_bytes).into_owned());
    Ok(())
}
