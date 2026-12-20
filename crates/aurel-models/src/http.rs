//! Shared HTTP helpers for provider adapters: cancellation, timeouts and
//! error classification.

use aurel_protocol::{ProviderError, ProviderErrorKind};
use reqwest::{RequestBuilder, Response};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(crate) const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const RESPONSE_HEADERS_TIMEOUT: Duration = Duration::from_secs(60);

/// Send a request while honoring cancellation and a response-header timeout.
pub(crate) async fn send_cancellable(
    builder: RequestBuilder,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<Response, ProviderError> {
    let result = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
        result = tokio::time::timeout(timeout, builder.send()) => result,
    };
    match result {
        Err(_) => Err(ProviderError::new(
            ProviderErrorKind::Timeout,
            format!(
                "provider did not respond within {} seconds",
                timeout.as_secs()
            ),
        )),
        Ok(Ok(response)) => Ok(response),
        Ok(Err(err)) => Err(map_transport_error(err)),
    }
}

/// Turn an unsuccessful HTTP response into a structured provider error.
pub(crate) async fn error_from_response(
    response: Response,
    cancel: &CancellationToken,
) -> ProviderError {
    let status = response.status().as_u16();
    let body = tokio::select! {
        _ = cancel.cancelled() => String::new(),
        text = response.text() => text.unwrap_or_default(),
    };
    ProviderError::from_http(status, &body)
}

/// Map a transport error while reading an in-progress stream.
pub(crate) fn map_stream_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        ProviderError::new(
            ProviderErrorKind::Timeout,
            format!("provider stream timed out: {err}"),
        )
    } else {
        ProviderError::new(
            ProviderErrorKind::Network,
            format!("provider stream was interrupted: {err}"),
        )
    }
}

fn map_transport_error(err: reqwest::Error) -> ProviderError {
    if err.is_timeout() {
        ProviderError::new(
            ProviderErrorKind::Timeout,
            format!("provider request timed out: {err}"),
        )
    } else if err.is_connect() {
        ProviderError::new(
            ProviderErrorKind::Network,
            format!("could not connect to provider: {err}"),
        )
    } else if err.is_builder() {
        ProviderError::new(
            ProviderErrorKind::Configuration,
            format!("invalid provider request: {err}"),
        )
    } else {
        ProviderError::new(
            ProviderErrorKind::Network,
            format!("provider request failed: {err}"),
        )
    }
}

/// Trim trailing slashes from a base URL.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}
