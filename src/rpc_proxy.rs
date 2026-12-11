use axum::Router;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::{any, post};
use hyper::body::Bytes;
use reqwest::StatusCode;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::config::AppConfig;

#[derive(Clone)]
struct RpcProxyState {
    config: Arc<RwLock<AppConfig>>,
    http_client: reqwest::Client,
    execution_client: reqwest::Client,
}

pub async fn run_internal_proxy(
    config: Arc<RwLock<AppConfig>>,
    http_client: reqwest::Client,
    helios_enabled: bool,
) -> eyre::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let mut app = Router::new().route("/execution", post(execution_proxy_handler));
    if helios_enabled {
        app = app
            .route("/execution/*path", post(execution_proxy_handler))
            .route("/consensus", any(consensus_proxy_handler))
            .route("/consensus/*path", any(consensus_proxy_handler));
    }
    let app = app.with_state(RpcProxyState {
        config,
        http_client,
        execution_client: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(15))
            .build()?,
    });

    info!("Starting internal RPC proxy on 127.0.0.1:{port}");
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            warn!("Internal RPC proxy failed: {}", e);
        }
    });

    Ok(port)
}

async fn execution_proxy_handler(State(state): State<RpcProxyState>, body: Bytes) -> Response {
    let rpcs = {
        let config = state.config.read().await;
        config.execution_rpcs.clone()
    };

    if rpcs.is_empty() {
        return Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(axum::body::Body::from("No execution RPCs configured"))
            .unwrap();
    }

    let request = serde_json::from_slice::<Value>(&body).ok();
    let retryable = request.as_ref().is_some_and(is_retryable_request);
    let mut last_rpc_error = None;

    for (index, rpc) in rpcs.iter().enumerate() {
        if index > 0 && !retryable {
            break;
        }
        let response = state
            .execution_client
            .post(rpc)
            .header("Content-Type", "application/json")
            .body(body.clone())
            .send()
            .await;

        if let Ok(res) = response {
            let status = res.status();
            if let Ok(bytes) = res.bytes().await {
                if status.is_success()
                    && bytes.is_empty()
                    && request.as_ref().is_some_and(is_notification)
                {
                    return json_response(status, bytes);
                }
                let reply = serde_json::from_slice::<Value>(&bytes).ok();
                if let Some(reply) = reply.as_ref().filter(|reply| {
                    request
                        .as_ref()
                        .is_some_and(|request| valid_reply(request, reply))
                }) {
                    if !retryable
                        || (!retryable_http_status(status) && !provider_error(reply))
                        || authoritative_error(reply)
                    {
                        return json_response(status, bytes);
                    }
                    last_rpc_error = Some((status, bytes));
                }
            }
            warn!(
                "Execution RPC #{} returned an unusable response (HTTP {status})",
                index + 1
            );
        } else {
            warn!("Execution RPC #{} could not be reached", index + 1);
        }
    }

    if let Some((status, bytes)) = last_rpc_error {
        return json_response(status, bytes);
    }

    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(axum::body::Body::from(
            "All configured execution RPCs failed",
        ))
        .unwrap()
}

fn json_response(status: StatusCode, bytes: Bytes) -> Response {
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(axum::body::Body::from(bytes))
        .unwrap()
}

fn is_retryable_request(request: &Value) -> bool {
    if let Some(batch) = request.as_array() {
        return !batch.is_empty()
            && batch
                .iter()
                .all(|call| call.is_object() && is_retryable_request(call));
    }
    if request.get("id").is_none() {
        return false;
    }
    matches!(
        request.get("method").and_then(Value::as_str),
        Some(
            "eth_call"
                | "eth_chainId"
                | "eth_blockNumber"
                | "eth_getBalance"
                | "eth_getCode"
                | "eth_getStorageAt"
                | "eth_getTransactionCount"
                | "eth_getBlockByHash"
                | "eth_getBlockByNumber"
                | "eth_getBlockReceipts"
                | "eth_getTransactionByHash"
                | "eth_getTransactionByBlockHashAndIndex"
                | "eth_getTransactionByBlockNumberAndIndex"
                | "eth_getTransactionReceipt"
                | "eth_getLogs"
                | "eth_getProof"
                | "eth_feeHistory"
                | "eth_gasPrice"
                | "eth_maxPriorityFeePerGas"
                | "eth_estimateGas"
                | "eth_createAccessList"
                | "net_version"
                | "web3_clientVersion"
        )
    )
}

fn is_notification(request: &Value) -> bool {
    if let Some(batch) = request.as_array() {
        return !batch.is_empty() && batch.iter().all(is_notification);
    }
    request.get("method").and_then(Value::as_str).is_some() && request.get("id").is_none()
}

fn valid_reply(request: &Value, reply: &Value) -> bool {
    if let Some(calls) = request.as_array() {
        let Some(replies) = reply.as_array() else {
            return false;
        };
        let mut ids = HashSet::new();
        for id in calls.iter().filter_map(|call| call.get("id")) {
            if !ids.insert(id.to_string()) {
                return false;
            }
        }
        return !replies.is_empty()
            && ids.len() == replies.len()
            && replies.iter().all(|reply| {
                valid_response_object(reply)
                    && reply
                        .get("id")
                        .is_some_and(|id| ids.remove(&id.to_string()))
            });
    }
    request.get("id").is_some()
        && request.get("id") == reply.get("id")
        && valid_response_object(reply)
}

fn valid_response_object(reply: &Value) -> bool {
    reply.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && match (reply.get("result"), reply.get("error")) {
            (Some(_), None) => true,
            (None, Some(error)) => {
                error.get("code").and_then(Value::as_i64).is_some()
                    && error.get("message").and_then(Value::as_str).is_some()
            }
            _ => false,
        }
}

fn retryable_http_status(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

fn provider_error(reply: &Value) -> bool {
    if let Some(batch) = reply.as_array() {
        return batch.iter().any(provider_error);
    }
    let Some(error) = reply.get("error") else {
        return false;
    };
    match error.get("code").and_then(Value::as_i64) {
        Some(-32601 | -32004 | -32005) => true, // Unsupported method or provider limit.
        Some(-32603) => {
            error.get("data").is_none_or(Value::is_null)
                && !error
                    .get("message")
                    .and_then(Value::as_str)
                    .is_some_and(|message| message.to_ascii_lowercase().contains("revert"))
        }
        _ => false,
    }
}

fn authoritative_error(reply: &Value) -> bool {
    if let Some(batch) = reply.as_array() {
        return batch.iter().any(authoritative_error);
    }
    reply.get("error").is_some() && !provider_error(reply)
}

async fn consensus_proxy_handler(State(state): State<RpcProxyState>, req: Request) -> Response {
    let rpcs = {
        let config = state.config.read().await;
        config.consensus_rpcs.clone()
    };

    if rpcs.is_empty() {
        return Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .body(axum::body::Body::from("No consensus RPCs configured"))
            .unwrap();
    }

    let method = req.method().clone();
    let original_uri = req.uri().clone();
    let original_path = original_uri.path();
    let proxy_path = original_path
        .strip_prefix("/consensus")
        .unwrap_or(original_path);
    let query = original_uri
        .query()
        .map(|q| format!("?{}", q))
        .unwrap_or_default();
    let path_query = format!("{}{}", proxy_path, query);
    let req_headers = req.headers().clone();

    let body_bytes = match axum::body::to_bytes(req.into_body(), 10 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => Bytes::new(),
    };

    for rpc in rpcs {
        let url = format!("{}{}", rpc.trim_end_matches('/'), path_query);
        let mut builder = state.http_client.request(method.clone(), &url);

        for (k, v) in req_headers.iter() {
            if k != hyper::header::HOST {
                builder = builder.header(k, v.clone());
            }
        }

        let client_req = builder.body(body_bytes.clone()).send().await;

        if let Ok(res) = client_req {
            if res.status().is_success() {
                let status = res.status();
                let res_headers = res.headers().clone();
                let bytes = res.bytes().await.unwrap_or_default();

                let mut response_builder = Response::builder().status(status);
                for (k, v) in res_headers.iter() {
                    response_builder = response_builder.header(k, v.clone());
                }

                return response_builder
                    .body(axum::body::Body::from(bytes))
                    .unwrap_or_else(|_| {
                        Response::builder()
                            .status(StatusCode::INTERNAL_SERVER_ERROR)
                            .body(axum::body::Body::empty())
                            .unwrap()
                    });
            } else {
                warn!("Consensus proxy: {} returned status {}", rpc, res.status());
            }
        } else if let Err(e) = client_req {
            warn!("Consensus proxy: request to {} failed: {}", rpc, e);
        }
    }

    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(axum::body::Body::from(
            "All configured consensus RPCs failed",
        ))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retries_reads_but_not_submissions_or_mixed_batches() {
        let read = json!({"jsonrpc":"2.0","method":"eth_call","id":1});
        let write = json!({"jsonrpc":"2.0","method":"eth_sendRawTransaction","id":2});
        assert!(is_retryable_request(&read));
        assert!(is_retryable_request(&json!([read.clone()])));
        assert!(!is_retryable_request(&write));
        assert!(!is_retryable_request(&json!([read, write])));
    }

    #[test]
    fn validates_batch_ids_and_distinguishes_provider_errors_from_reverts() {
        let calls = json!([{"id":1},{"id":2}]);
        let success = json!({"jsonrpc":"2.0","id":1,"result":"0x"});
        let limited =
            json!({"jsonrpc":"2.0","id":2,"error":{"code":-32005,"message":"Limit exceeded"}});
        let revert = json!({"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"execution reverted","data":"0x"}});
        let read_batch = json!([limited.clone(), success]);
        assert!(valid_reply(&calls, &read_batch));
        assert!(provider_error(&read_batch));
        assert!(!authoritative_error(&read_batch));
        assert!(authoritative_error(&json!([limited.clone(), revert])));
        assert!(!valid_reply(&calls, &json!([limited.clone(), limited])));
        assert!(!valid_reply(&json!({"id":1}), &json!({"id":1})));
    }

    #[tokio::test]
    async fn proxy_falls_back_on_provider_errors_but_not_reverts_or_submissions() {
        async fn upstream(body: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let router = Router::new().route("/", post(move || async move { body }));
                axum::serve(listener, router).await.unwrap();
            });
            format!("http://{address}")
        }

        let provider_error =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#;
        let revert = r#"{"jsonrpc":"2.0","id":1,"error":{"code":3,"message":"execution reverted","data":"0x"}}"#;
        let success = r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
        let fallback = upstream(success).await;
        let config: AppConfig = serde_json::from_value(json!({})).unwrap();
        let config = Arc::new(RwLock::new(config));
        let client = reqwest::Client::new();
        let proxy_port = run_internal_proxy(config.clone(), client.clone(), false)
            .await
            .unwrap();
        let base = format!("http://127.0.0.1:{proxy_port}");

        for (primary_body, method, expected) in [
            (provider_error, "eth_call", success),
            ("not JSON", "eth_call", success),
            (revert, "eth_call", revert),
            (provider_error, "eth_sendRawTransaction", provider_error),
        ] {
            let primary = upstream(primary_body).await;
            config.write().await.execution_rpcs = vec![primary, fallback.clone()];
            let reply = client
                .post(format!("{base}/execution"))
                .json(&json!({"jsonrpc":"2.0","id":1,"method":method}))
                .send()
                .await
                .unwrap();
            assert_eq!(reply.status(), StatusCode::OK);
            assert_eq!(reply.text().await.unwrap(), expected);
        }
        assert_eq!(
            client
                .get(format!("{base}/consensus"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
