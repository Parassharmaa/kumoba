use super::{Body, error_response, json_response, read_json_within};
use crate::{service::Service, stderr::Level};
use hyper::{Request, Response, body::Incoming};
use serde_json::json;
use std::{sync::Arc, time::Duration};

const PAIR_LIMIT: usize = 16 * 1024;
const PAIR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

fn pair_refused(status: u16, code: &str, message: impl Into<String>) -> Response<Body> {
    json_response(status, json!({"error": code, "message": message.into()}))
}

pub(super) async fn pair(
    request: Request<Incoming>,
    service: Arc<Service>,
    tokens: Arc<crate::tokens::Tokens>,
    peer: crate::pairing::Peer,
) -> Response<Body> {
    use crate::pairing::Refusal;
    let Some(pairing) = service.pairing() else {
        return pair_refused(
            404,
            "not_found",
            "pairing is not set up on this host: run kumobad host init",
        );
    };
    let body = match read_json_within::<crate::pairing::PairRequest>(
        request.into_body(),
        PAIR_LIMIT,
        PAIR_BODY_TIMEOUT,
    )
    .await
    {
        Ok(body) => body,
        Err(error) => return error_response(error),
    };
    let host_id = service.host_id().to_string();
    let token = tokens.current();
    let outcome = tokio::task::spawn_blocking(move || {
        pairing.pair(
            &body,
            &token,
            &host_id,
            peer,
            std::time::Instant::now(),
            crate::service::now_ms(),
        )
    })
    .await
    .unwrap_or_else(|error| Err(Refusal::Internal(error.to_string())));
    match outcome {
        Ok(paired) => {
            crate::stderr::event(
                Level::Info,
                "paired",
                json!({
                    "name": paired.name,
                    "notAfterMs": paired.not_after_ms,
                }),
            );
            json_response(
                200,
                serde_json::to_value(paired).expect("a pairing reply serializes"),
            )
        }
        Err(Refusal::Locked(wait)) => {
            let mut response = pair_refused(
                429,
                "rate_limited",
                "too many failed pairing attempts; try again later",
            );
            response.headers_mut().insert(
                hyper::header::RETRY_AFTER,
                hyper::header::HeaderValue::from(wait.as_secs().max(1)),
            );
            response
        }
        Err(Refusal::Token) => {
            crate::stderr::event(
                Level::Warn,
                "pair_refused",
                json!({"reason": "unknown, used or expired pairing token"}),
            );
            pair_refused(
                403,
                "forbidden",
                "the pairing token is unknown, used or expired: print a new code with kumobad host pair-code",
            )
        }
        Err(Refusal::Invalid(message)) => pair_refused(400, "invalid_request", message),
        Err(Refusal::Stale) => {
            crate::stderr::event(
                Level::Warn,
                "pair_refused",
                json!({"reason": "the client CA on disk is not the one kumobad has loaded"}),
            );
            pair_refused(
                503,
                "unavailable",
                "the host's client CA was replaced on disk but kumobad has not loaded it yet: send kumobad SIGHUP, then pair again with the same code",
            )
        }
        Err(Refusal::Internal(message)) => {
            crate::stderr::event(Level::Error, "pair_failed", json!({"error": message}));
            pair_refused(500, "internal", "pairing failed on the host")
        }
    }
}
