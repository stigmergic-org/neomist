mod ccip_gateway;

use alloy::contract::Error as ContractError;
use alloy::ens::namehash;
use alloy::primitives::{Address, B256, Bytes as AlloyBytes, address, keccak256};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::TransactionRequest;
use alloy::sol;
use alloy::sol_types::{SolCall, SolError};
use axum::body::Body;
use axum::http::Method;
use axum::http::{Request, Response, StatusCode, header::HOST};
use eyre::{Report, Result, WrapErr};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::warn;
use url::form_urlencoded;

use crate::constants::MFS_CACHE_DIR;
use crate::site_error;
use crate::state::AppState;

pub(crate) use ccip_gateway::build_ccip_gateway_client;

sol! {
    interface UniversalResolver {
        function resolve(bytes name, bytes data) view returns (bytes result, address resolver);
    }

    interface EnsResolver {
        function addr(bytes32 node) view returns (address);
        function contenthash(bytes32 node) view returns (bytes);
    }

    error ResolverNotFound(bytes name);
    error UnsupportedResolverProfile(bytes4 selector);

    #[sol(rpc)]
    contract WeiNameService {
        function addr(bytes32 node) view returns (address);
        function contenthash(bytes32 node) view returns (bytes);
    }

    #[sol(rpc)]
    interface OffchainLookupCallback {
        function resolveWithProof(bytes response, bytes extra_data) view returns (bytes);
    }

    #[derive(Debug)]
    error OffchainLookup(
        address sender,
        string[] urls,
        bytes call_data,
        bytes4 callback_function,
        bytes extra_data
    );
}

const WEI_NODE: B256 =
    alloy::primitives::b256!("0xa82820059d5df798546bcc2985157a77c3eef25eba9ba01899927333efacbd6f");
const WEI_REGISTRY: Address = address!("0x0000000000696760E15f265e828DB644A0c242EB");
// Canonical ENS DAO proxy, not a particular Universal Resolver implementation.
const UNIVERSAL_RESOLVER_ADDRESS: Address = address!("0xeEeEEEeE14D718C2B47D9923Deab1335E144EeEe");
const OFFLINE_LOOKUP_PATTERNS: &[&str] = &[
    "dns error",
    "error sending request",
    "failed to lookup address information",
    "network is unreachable",
    "no route to host",
    "temporarily unavailable",
    "connection refused",
    "connection reset",
    "host is down",
    "host unreachable",
    "network unreachable",
    "timed out",
    "timeout",
];
const HELIOS_SYNC_LOOKUP_PATTERNS: &[&str] = &["out of sync", "seconds behind"];
const HELIOS_MAX_RETRYABLE_SYNC_LAG_SECS: u64 = 300;
const HELIOS_RESTART_SYNC_LAG_SECS: u64 = 3600;
const HELIOS_RESTART_WAIT_TIMEOUT_SECS: u64 = 15;
const LOOKUP_RETRY_DELAYS_MS: &[u64] = &[300, 1000];
const MAX_CCIP_REDIRECTS: usize = 4;

const IPFS_CODEC: u64 = 0xe3;
const IPNS_CODEC: u64 = 0xe5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ContenthashResolution {
    #[default]
    Onchain,
    CcipRead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", content = "target", rename_all = "lowercase")]
pub enum ResolvedContenthash {
    Ipfs(String),
    Ipns(String),
}

impl ResolvedContenthash {
    pub fn target(&self) -> &str {
        match self {
            Self::Ipfs(target) | Self::Ipns(target) => target,
        }
    }

    pub fn gateway_url(
        &self,
        gateway_port: u16,
        remote_gateway_url: Option<&str>,
        path: &str,
    ) -> String {
        if let Some(base) = remote_gateway_url {
            return format!(
                "{}{}{path}",
                base.trim_end_matches('/'),
                self.gateway_path_prefix()
            );
        }
        match self {
            Self::Ipfs(cid) => format!("http://{cid}.ipfs.localhost:{gateway_port}{path}"),
            Self::Ipns(name) => format!("http://127.0.0.1:{gateway_port}/ipns/{name}{path}"),
        }
    }

    /// Path-gateway prefix (`/ipfs/<cid>` or `/ipns/<name>`) used with a remote gateway.
    pub fn gateway_path_prefix(&self) -> String {
        match self {
            Self::Ipfs(cid) => format!("/ipfs/{cid}"),
            Self::Ipns(name) => format!("/ipns/{name}"),
        }
    }

    fn resolved_cid(&self) -> Option<&str> {
        match self {
            Self::Ipfs(cid) => Some(cid),
            Self::Ipns(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedContenthashMetadata {
    pub contenthash: ResolvedContenthash,
    #[serde(default)]
    pub resolution: ContenthashResolution,
}

impl ResolvedContenthashMetadata {
    fn new(contenthash: ResolvedContenthash, resolution: ContenthashResolution) -> Self {
        Self {
            contenthash,
            resolution,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ContenthashRecord {
    Missing,
    Supported(ResolvedContenthash),
    UnsupportedCodec(u64),
    Invalid(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContenthashLookup {
    record: ContenthashRecord,
    resolution: ContenthashResolution,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolverCallOutcome {
    data: AlloyBytes,
    used_ccip_read: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GatewayRequest {
    sender: Address,
    urls: Vec<String>,
    call_data: AlloyBytes,
    callback_selector: [u8; 4],
    extra_data: AlloyBytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnsRecord<T> {
    value: T,
    resolution: ContenthashResolution,
}

pub async fn proxy_request(state: &AppState, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let host = parts
        .headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    let host_only = host.split(':').next().unwrap_or("");
    let ens_name = host_only.trim_end_matches(".localhost");

    let path = parts.uri.path();
    let query = parts.uri.query();
    let wants_html_error_page = site_error::prefers_html_error_page(&parts.headers);
    let should_track_access = should_track_access(&parts);

    let (contenthash, contenthash_metadata, refresh_cache) =
        match resolve_contenthash_record(state, ens_name).await {
            Ok(lookup) => match contenthash_lookup_outcome(lookup, ens_name, path, wants_html_error_page) {
                Ok(outcome) => outcome,
                Err(response) => return response,
            },
            Err(err) => {
                if is_cached_contenthash_fallback_lookup_error(&err) {
                    match latest_cached_contenthash(state, ens_name).await {
                        Ok(Some(contenthash)) => {
                            warn!(
                                "ENS lookup failed for {ens_name} while ENS backend was unavailable, using cached target {}: {err:?}",
                                contenthash.target()
                            );
                            (contenthash, None, false)
                        }
                        Ok(None) => {
                            warn!(
                                "ENS lookup failed for {ens_name} while ENS backend was unavailable and no cached record is available: {err:?}"
                            );
                            let retry_outcome =
                                match wait_for_helios_recovery_and_retry_contenthash(state, ens_name, &err)
                                    .await
                                {
                                Ok(Some(lookup)) => {
                                    match contenthash_lookup_outcome(
                                        lookup,
                                        ens_name,
                                        path,
                                        wants_html_error_page,
                                    ) {
                                        Ok(outcome) => Some(outcome),
                                        Err(response) => return response,
                                    }
                                }
                                Ok(None) => None,
                                Err(retry_err) => {
                                    warn!(
                                        "ENS lookup retry after Helios recovery failed for {ens_name}: {retry_err:?}"
                                    );
                                    let detail = format!(
                                        "Failed to resolve contenthash via ENS backend: {err:#}. Retry after Helios recovery failed: {retry_err:#}"
                                    );
                                    return ens_lookup_failed_response(
                                        ens_name,
                                        path,
                                        wants_html_error_page,
                                        Some(&detail),
                                    );
                                }
                            };
                            if let Some(outcome) = retry_outcome {
                                outcome
                            } else {
                                let detail = format!("Failed to resolve contenthash via ENS backend: {err:#}");
                                return ens_lookup_failed_response(
                                    ens_name,
                                    path,
                                    wants_html_error_page,
                                    Some(&detail),
                                );
                            }
                        }
                        Err(cache_err) => {
                            warn!(
                                "ENS lookup failed for {ens_name} and cached fallback lookup failed: {err:?}; cache error: {cache_err:?}"
                            );
                            let detail = format!(
                                "Failed to resolve contenthash via ENS backend: {err:#}. Cached fallback also failed: {cache_err:#}"
                            );
                            return ens_lookup_failed_response(
                                ens_name,
                                path,
                                wants_html_error_page,
                                Some(&detail),
                            );
                        }
                    }
                } else {
                    warn!("ENS lookup failed for {ens_name}: {err:?}");
                    let detail = format!("{err:#}");
                    return ens_lookup_failed_response(
                        ens_name,
                        path,
                        wants_html_error_page,
                        Some(&detail),
                    );
                }
            }
        };

    if refresh_cache
        && let Some(metadata) = contenthash_metadata.as_ref()
        && let Err(err) = crate::cache::write_contenthash_metadata(state, ens_name, metadata).await
    {
        warn!("Contenthash metadata update failed for {ens_name}: {err}");
    }

    if refresh_cache {
        if let Err(err) = update_mfs_cache(state, ens_name, &contenthash, should_track_access).await {
            warn!("MFS cache update failed for {ens_name}: {err}");
        }
    } else if should_track_access && let Err(err) = touch_latest_cached_snapshot(state, ens_name).await {
        warn!("Snapshot access update failed for {ens_name}: {err}");
    }

    let remote_gateway_url = state.ipfs_gateway_url.as_deref();
    let mut url = contenthash.gateway_url(state.ipfs_gateway_port, remote_gateway_url, path);
    // A remote path gateway redirects to `/ipfs/<cid>/dir/`; strip that prefix so the
    // browser stays on the `.eth` origin.
    let content_root = remote_gateway_url.map(|base| {
        format!("{}{}", base.trim_end_matches('/'), contenthash.gateway_path_prefix())
    });
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }

    let body_bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Body::from("Invalid request body"))
                .unwrap();
        }
    };

    let client = if remote_gateway_url.is_some() {
        let Some(client) = crate::ipfs::ipfs_proxy_client() else {
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from("IPFS proxy client unavailable"))
                .unwrap();
        };
        client
    } else {
        &state.http_client
    };
    let mut req_builder = client.request(parts.method.clone(), url);

    for (name, value) in parts.headers.iter() {
        let name_str = name.as_str();
        if name_str.eq_ignore_ascii_case("host")
            || name_str.eq_ignore_ascii_case("connection")
            || name_str.eq_ignore_ascii_case("keep-alive")
            || name_str.eq_ignore_ascii_case("proxy-authenticate")
            || name_str.eq_ignore_ascii_case("proxy-authorization")
            || name_str.eq_ignore_ascii_case("te")
            || name_str.eq_ignore_ascii_case("trailers")
            || name_str.eq_ignore_ascii_case("transfer-encoding")
            || name_str.eq_ignore_ascii_case("upgrade")
        {
            continue;
        }
        req_builder = req_builder.header(name, value);
    }

    let upstream = match req_builder.body(body_bytes).send().await {
        Ok(resp) => resp,
        Err(err) => {
            let detail = format!("IPFS gateway request failed: {err}");
            return site_error::build_site_error_response(
                StatusCode::BAD_GATEWAY,
                wants_html_error_page,
                "Content load failed",
                "NeoMist resolved this domain but could not load content from the configured IPFS gateway.",
                Some(&detail),
                ens_name,
                path,
            );
        }
    };

    let status = upstream.status();
    let upstream_content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let upstream_headers = upstream
        .headers()
        .iter()
        .filter_map(|(name, value)| {
        let name_str = name.as_str();
        if name_str.eq_ignore_ascii_case("connection")
            || name_str.eq_ignore_ascii_case("keep-alive")
            || name_str.eq_ignore_ascii_case("proxy-authenticate")
            || name_str.eq_ignore_ascii_case("proxy-authorization")
            || name_str.eq_ignore_ascii_case("te")
            || name_str.eq_ignore_ascii_case("trailers")
            || name_str.eq_ignore_ascii_case("transfer-encoding")
            || name_str.eq_ignore_ascii_case("upgrade")
        {
            return None;
        }
        if status.is_redirection()
            && name_str.eq_ignore_ascii_case("location")
            && let Some(root) = content_root.as_deref()
            && let Ok(location) = value.to_str()
            && let Some(rewritten) =
                crate::ipfs::rewrite_gateway_location(upstream.url(), root, location)
        {
            return Some((name.clone(), rewritten));
        }
        Some((name.clone(), value.clone()))
    })
        .collect::<Vec<_>>();

    match upstream.bytes().await {
        Ok(bytes) => {
            if wants_html_error_page && (status.is_client_error() || status.is_server_error()) {
                let detail = site_error::summarize_error_detail(upstream_content_type.as_deref(), &bytes)
                    .or_else(|| Some(status.to_string()));
                let (title, summary) = ens_gateway_error_copy(status);
                return site_error::build_site_error_response(
                    status,
                    true,
                    title,
                    summary,
                    detail.as_deref(),
                    ens_name,
                    path,
                );
            }

            let mut builder = Response::builder().status(status);
            for (name, value) in upstream_headers {
                builder = builder.header(name, value);
            }
            builder.body(Body::from(bytes)).unwrap()
        }
        Err(err) => {
            let detail = format!("IPFS gateway response failed: {err}");
            site_error::build_site_error_response(
                StatusCode::BAD_GATEWAY,
                wants_html_error_page,
                "Content load failed",
                "NeoMist resolved this domain but could not read the response from the configured IPFS gateway.",
                Some(&detail),
                ens_name,
                path,
            )
        }
    }
}

pub async fn pin_cid(state: &AppState, cid: &str) -> Result<()> {
    pin_content(state, &ResolvedContenthash::Ipfs(cid.to_string())).await
}

pub async fn pin_content(state: &AppState, contenthash: &ResolvedContenthash) -> Result<()> {
    let pin_target = snapshot_ipfs_path(state, contenthash).await?;
    let pin_url = format!(
        "{}/api/v0/pin/add?arg={}",
        state.ipfs_api_url,
        encode_arg(&pin_target)
    );
    let response = state
        .http_client
        .post(pin_url)
        .send()
        .await
        .wrap_err("Failed to pin contenthash target")?;
    if !response.status().is_success() {
        return Err(eyre::eyre!("Pin failed with status {}", response.status()));
    }
    Ok(())
}

pub async fn update_mfs_cache(
    state: &AppState,
    site: &str,
    contenthash: &ResolvedContenthash,
    should_track_access: bool,
) -> Result<bool> {
    let base_path = cache_base_path(site);
    let resolved_cid = snapshot_cid(state, contenthash).await?;

    let latest = latest_mfs_entry(state, &base_path).await?;
    if let Some((timestamp, existing_cid)) = &latest {
        if existing_cid == &resolved_cid {
            if should_track_access {
                crate::cache::touch_snapshot_access(state, site, timestamp).await?;
            }
            return Ok(false);
        }
    }

    let mut ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .wrap_err("Failed to get timestamp")?
        .as_secs();

    let mut target = format!("{base_path}/{ts}");
    let mut attempts = 0;
    while mfs_path_exists(state, &target).await? && attempts < 5 {
        ts += 1;
        target = format!("{base_path}/{ts}");
        attempts += 1;
    }

    let copy_url = format!(
        "{}/api/v0/files/cp?arg={}&arg={}&parents=true",
        state.ipfs_api_url,
        encode_arg(&format!("/ipfs/{resolved_cid}")),
        encode_arg(&target)
    );
    let response = state
        .http_client
        .post(copy_url)
        .send()
        .await
        .wrap_err("Failed to copy contenthash target into MFS")?;
    if !response.status().is_success() {
        return Err(eyre::eyre!(
            "MFS copy failed with status {}",
            response.status()
        ));
    }

    if should_track_access {
        crate::cache::touch_snapshot_access(state, site, &ts.to_string()).await?;
    }

    Ok(true)
}

async fn touch_latest_cached_snapshot(state: &AppState, site: &str) -> Result<()> {
    let Some((timestamp, _cid)) = latest_mfs_entry(state, &cache_base_path(site)).await? else {
        return Ok(());
    };
    crate::cache::touch_snapshot_access(state, site, &timestamp).await?;
    Ok(())
}

async fn snapshot_ipfs_path(state: &AppState, contenthash: &ResolvedContenthash) -> Result<String> {
    Ok(format!("/ipfs/{}", snapshot_cid(state, contenthash).await?))
}

async fn snapshot_cid(state: &AppState, contenthash: &ResolvedContenthash) -> Result<String> {
    match contenthash.resolved_cid() {
        Some(cid) => Ok(cid.to_string()),
        None => resolve_ipns_cid(state, contenthash.target()).await,
    }
}

async fn resolve_ipns_cid(state: &AppState, name: &str) -> Result<String> {
    let url = format!(
        "{}/api/v0/name/resolve?arg={}&recursive=true",
        state.ipfs_api_url,
        encode_arg(&format!("/ipns/{name}"))
    );
    let response = state
        .http_client
        .post(url)
        .send()
        .await
        .wrap_err("Failed to resolve IPNS target")?;
    if !response.status().is_success() {
        return Err(eyre::eyre!(
            "IPNS resolve failed with status {}",
            response.status()
        ));
    }

    let body: serde_json::Value = response
        .json()
        .await
        .wrap_err("Failed to parse IPNS resolve response")?;
    let path = body
        .get("Path")
        .and_then(|value| value.as_str())
        .ok_or_else(|| eyre::eyre!("IPNS resolve response missing Path"))?;
    let cid = path
        .strip_prefix("/ipfs/")
        .and_then(|value| value.split('/').next())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| eyre::eyre!("IPNS resolve response missing root CID"))?;
    Ok(cid.to_string())
}

async fn latest_mfs_entry(state: &AppState, base_path: &str) -> Result<Option<(String, String)>> {
    let list_url = format!(
        "{}/api/v0/files/ls?arg={}",
        state.ipfs_api_url,
        encode_arg(base_path)
    );
    let response = state
        .http_client
        .post(list_url)
        .send()
        .await
        .wrap_err("Failed to list MFS directory")?;

    if !response.status().is_success() {
        return Ok(None);
    }

    let body: serde_json::Value = response
        .json()
        .await
        .wrap_err("Failed to parse MFS ls response")?;

    let entries = body
        .get("Entries")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();

    let mut latest: Option<(String, String)> = None;
    let mut latest_ts: u64 = 0;

    for entry in entries {
        let name = match entry.get("Name").and_then(|value| value.as_str()) {
            Some(name) => name,
            None => continue,
        };
        let ts: u64 = match name.parse() {
            Ok(ts) => ts,
            Err(_) => continue,
        };

        if ts >= latest_ts {
            let path = format!("{}/{}", base_path, name);
            if let Ok(hash) = mfs_stat_hash(state, &path).await {
                latest_ts = ts;
                latest = Some((name.to_string(), hash));
            }
        }
    }

    Ok(latest)
}

pub async fn latest_cached_cid(state: &AppState, site: &str) -> Result<Option<String>> {
    Ok(latest_mfs_entry(state, &cache_base_path(site))
        .await?
        .map(|(_, cid)| cid))
}

async fn latest_cached_contenthash(state: &AppState, site: &str) -> Result<Option<ResolvedContenthash>> {
    if let Some(metadata) = crate::cache::read_contenthash_metadata(state, site).await? {
        return Ok(Some(metadata.contenthash));
    }

    Ok(latest_cached_cid(state, site).await?.map(ResolvedContenthash::Ipfs))
}

async fn mfs_stat_hash(state: &AppState, path: &str) -> Result<String> {
    let url = format!(
        "{}/api/v0/files/stat?arg={}",
        state.ipfs_api_url,
        encode_arg(path)
    );
    let response = state
        .http_client
        .post(url)
        .send()
        .await
        .wrap_err("Failed to stat MFS path")?;
    if !response.status().is_success() {
        return Err(eyre::eyre!(
            "MFS stat failed with status {}",
            response.status()
        ));
    }
    let body: serde_json::Value = response
        .json()
        .await
        .wrap_err("Failed to parse MFS stat response")?;
    let hash = body
        .get("Hash")
        .and_then(|value| value.as_str())
        .ok_or_else(|| eyre::eyre!("MFS stat missing Hash"))?;
    Ok(hash.to_string())
}

async fn mfs_path_exists(state: &AppState, path: &str) -> Result<bool> {
    let url = format!(
        "{}/api/v0/files/stat?arg={}",
        state.ipfs_api_url,
        encode_arg(path)
    );
    let response = state.http_client.post(url).send().await;
    Ok(response
        .map(|resp| resp.status().is_success())
        .unwrap_or(false))
}

fn encode_arg(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn cache_base_path(site: &str) -> String {
    let safe_site = site.replace('/', "_");
    format!("{MFS_CACHE_DIR}/{safe_site}")
}

fn should_track_access(parts: &axum::http::request::Parts) -> bool {
    if parts.method != Method::GET && parts.method != Method::HEAD {
        return false;
    }

    match parts
        .headers
        .get("sec-fetch-dest")
        .and_then(|value| value.to_str().ok())
    {
        Some("document") | Some("iframe") => true,
        Some(_) => false,
        None => true,
    }
}

fn ens_lookup_failed_response(
    ens_name: &str,
    path: &str,
    wants_html_error_page: bool,
    detail: Option<&str>,
) -> Response<Body> {
    site_error::build_site_error_response(
        StatusCode::BAD_GATEWAY,
        wants_html_error_page,
        "Name lookup failed",
        "NeoMist could not resolve contenthash for this .eth or .wei domain.",
        detail.or(Some("ENS lookup failed")),
        ens_name,
        path,
    )
}

fn contenthash_lookup_outcome(
    lookup: ContenthashLookup,
    ens_name: &str,
    path: &str,
    wants_html_error_page: bool,
) -> std::result::Result<
    (ResolvedContenthash, Option<ResolvedContenthashMetadata>, bool),
    Response<Body>,
> {
    match lookup {
        ContenthashLookup {
            record: ContenthashRecord::Supported(contenthash),
            resolution,
        } => {
            let metadata = ResolvedContenthashMetadata::new(contenthash.clone(), resolution);
            Ok((contenthash, Some(metadata), true))
        }
        ContenthashLookup {
            record: ContenthashRecord::Missing,
            ..
        } => Err(site_error::build_site_error_response(
            StatusCode::NOT_FOUND,
            wants_html_error_page,
            "No contenthash record",
            "This domain does not have an IPFS or IPNS contenthash record, so NeoMist has no site content to load.",
            Some("Resolver returned no contenthash for this name."),
            ens_name,
            path,
        )),
        ContenthashLookup {
            record: ContenthashRecord::UnsupportedCodec(codec),
            ..
        } => {
            let detail = format!(
                "Unsupported contenthash codec 0x{codec:x}. NeoMist currently supports only IPFS and IPNS contenthash records."
            );
            Err(site_error::build_site_error_response(
                StatusCode::BAD_GATEWAY,
                wants_html_error_page,
                "Unsupported contenthash",
                "This domain uses unsupported contenthash protocol. NeoMist supports only IPFS and IPNS contenthash records.",
                Some(&detail),
                ens_name,
                path,
            ))
        }
        ContenthashLookup {
            record: ContenthashRecord::Invalid(reason),
            ..
        } => {
            let detail = format!("Contenthash record is malformed: {reason}");
            Err(site_error::build_site_error_response(
                StatusCode::BAD_GATEWAY,
                wants_html_error_page,
                "Invalid contenthash record",
                "This domain has contenthash record, but resolver returned malformed data.",
                Some(&detail),
                ens_name,
                path,
            ))
        }
    }
}

fn ens_gateway_error_copy(status: StatusCode) -> (&'static str, &'static str) {
    if status == StatusCode::NOT_FOUND {
        (
            "Page not found",
            "Domain resolved, but the requested path was not found on the configured IPFS gateway.",
        )
    } else if status.is_server_error() {
        (
            "Kubo gateway error",
            "NeoMist resolved this domain, but the configured IPFS gateway failed before the site could load.",
        )
    } else {
        (
            "Content load failed",
            "NeoMist resolved this domain, but the configured IPFS gateway returned an error.",
        )
    }
}

fn is_offline_lookup_error(err: &Report) -> bool {
    err.chain()
        .any(|cause| looks_like_offline_lookup_message(&cause.to_string()))
}

fn is_cached_contenthash_fallback_lookup_error(err: &Report) -> bool {
    is_offline_lookup_error(err) || is_helios_sync_lookup_error(err)
}

fn is_retryable_lookup_error(err: &Report) -> bool {
    err.chain()
        .any(|cause| looks_like_retryable_lookup_message(&cause.to_string()))
}

fn is_helios_sync_lookup_error(err: &Report) -> bool {
    err.chain()
        .any(|cause| looks_like_helios_sync_lookup_message(&cause.to_string()))
}

fn looks_like_offline_lookup_message(message: &str) -> bool {
    message_matches_patterns(message, OFFLINE_LOOKUP_PATTERNS)
}

fn looks_like_retryable_lookup_message(message: &str) -> bool {
    looks_like_offline_lookup_message(message)
        || helios_sync_lag_seconds(message)
            .map(|lag_secs| lag_secs <= HELIOS_MAX_RETRYABLE_SYNC_LAG_SECS)
            .unwrap_or_else(|| looks_like_helios_sync_lookup_message(message))
}

fn looks_like_helios_sync_lookup_message(message: &str) -> bool {
    message_matches_patterns(message, HELIOS_SYNC_LOOKUP_PATTERNS)
}

fn helios_sync_lag_seconds(message: &str) -> Option<u64> {
    let message = message.to_ascii_lowercase();
    let prefix = message.split_once("seconds behind")?.0;
    prefix
        .rsplit(|ch: char| !ch.is_ascii_digit())
        .find(|segment| !segment.is_empty())?
        .parse()
        .ok()
}

fn lookup_error_helios_sync_lag_seconds(err: &Report) -> Option<u64> {
    err.chain()
        .find_map(|cause| helios_sync_lag_seconds(&cause.to_string()))
}

pub(crate) fn maybe_schedule_helios_restart_for_error(
    state: &AppState,
    host: &str,
    lookup_kind: &str,
    err: &Report,
) {
    if !state.helios_has_synced.load(Ordering::Relaxed) {
        return;
    }

    let waiting_for_restart = lookup_error_helios_sync_lag_seconds(err)
        .map(|lag_secs| lag_secs >= HELIOS_RESTART_SYNC_LAG_SECS)
        .unwrap_or(false)
        || is_offline_lookup_error(err);
    if !waiting_for_restart {
        return;
    }

    let Some(helios_runtime) = state.helios_runtime.as_ref() else {
        return;
    };

    helios_runtime.maybe_schedule_restart(
        state.tray_state.clone(),
        host,
        lookup_kind,
        lookup_error_helios_sync_lag_seconds(err).unwrap_or(0),
    );
}

async fn wait_for_helios_recovery_and_retry_contenthash(
    state: &AppState,
    ens_name: &str,
    err: &Report,
) -> Result<Option<ContenthashLookup>> {
    let Some(helios_runtime) = state.helios_runtime.as_ref() else {
        return Ok(None);
    };

    let waiting_for_initial_sync = !state.helios_has_synced.load(Ordering::Relaxed)
        && !helios_runtime.is_current_client_synced();
    let waiting_for_restart = (state.helios_has_synced.load(Ordering::Relaxed)
        && is_offline_lookup_error(err))
        || lookup_error_helios_sync_lag_seconds(err)
        .map(|lag_secs| lag_secs >= HELIOS_RESTART_SYNC_LAG_SECS)
        .unwrap_or(false);

    if !waiting_for_initial_sync && !waiting_for_restart {
        return Ok(None);
    }

    if helios_runtime.is_current_client_synced() {
        warn!("Helios already recovered for {ens_name}; retrying ENS contenthash lookup");
        return resolve_contenthash_record(state, ens_name).await.map(Some);
    }

    let sync_epoch = helios_runtime.current_sync_epoch();
    let wait_reason = if waiting_for_initial_sync {
        "initial Helios sync"
    } else {
        "Helios restart"
    };

    warn!(
        "ENS lookup failed for {ens_name} with no cached record; waiting up to {HELIOS_RESTART_WAIT_TIMEOUT_SECS}s for {wait_reason}"
    );

    if !helios_runtime
        .wait_for_sync_after(sync_epoch, Duration::from_secs(HELIOS_RESTART_WAIT_TIMEOUT_SECS))
        .await
    {
        warn!(
            "Helios did not recover within {HELIOS_RESTART_WAIT_TIMEOUT_SECS}s for {ens_name}"
        );
        return Ok(None);
    }

    warn!("Helios recovered for {ens_name}; retrying ENS contenthash lookup");
    resolve_contenthash_record(state, ens_name).await.map(Some)
}

fn message_matches_patterns(message: &str, patterns: &[&str]) -> bool {
    let message = message.to_ascii_lowercase();
    patterns.iter().any(|pattern| message.contains(pattern))
}

async fn with_lookup_retries<T, F, Fut>(host: &str, lookup_kind: &str, lookup: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    with_lookup_retries_using_delays(host, lookup_kind, LOOKUP_RETRY_DELAYS_MS, lookup).await
}

async fn with_lookup_retries_using_delays<T, F, Fut>(
    host: &str,
    lookup_kind: &str,
    retry_delays_ms: &[u64],
    mut lookup: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let total_attempts = retry_delays_ms.len() + 1;

    for attempt in 0..total_attempts {
        match lookup().await {
            Ok(value) => return Ok(value),
            Err(err) if is_retryable_lookup_error(&err) && attempt + 1 < total_attempts => {
                let delay_ms = retry_delays_ms[attempt];
                warn!(
                    "Transient {lookup_kind} lookup failed for {host} on attempt {} of {total_attempts}: {err:#}; retrying in {delay_ms}ms",
                    attempt + 1,
                );
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(err) => return Err(err),
        }
    }

    unreachable!("lookup retry loop must return on success or final error")
}

#[cfg(test)]
fn decode_contenthash(bytes: &AlloyBytes) -> Option<ResolvedContenthash> {
    match inspect_contenthash(bytes) {
        ContenthashRecord::Supported(contenthash) => Some(contenthash),
        ContenthashRecord::Missing
        | ContenthashRecord::UnsupportedCodec(_)
        | ContenthashRecord::Invalid(_) => None,
    }
}

fn inspect_contenthash(bytes: &AlloyBytes) -> ContenthashRecord {
    if bytes.is_empty() {
        return ContenthashRecord::Missing;
    }

    let Some((codec, index)) = decode_varint(bytes) else {
        return ContenthashRecord::Invalid("could not decode contenthash prefix");
    };

    match codec {
        IPFS_CODEC | IPNS_CODEC => {
            let cid_bytes = &bytes[index..];
            let Ok(cid) = cid::Cid::try_from(cid_bytes) else {
                return ContenthashRecord::Invalid("payload is not valid CID data");
            };

            match codec {
                IPFS_CODEC => ContenthashRecord::Supported(ResolvedContenthash::Ipfs(cid.to_string())),
                IPNS_CODEC => ContenthashRecord::Supported(ResolvedContenthash::Ipns(cid.to_string())),
                _ => unreachable!(),
            }
        }
        _ => ContenthashRecord::UnsupportedCodec(codec),
    }
}

async fn resolve_contenthash_record(state: &AppState, host: &str) -> Result<ContenthashLookup> {
    let result = with_lookup_retries(host, "contenthash", || async {
        if host.ends_with(".wei") {
            resolve_wei_contenthash_record_once(state.ens_provider.as_ref(), host).await
        } else {
            resolve_ens_contenthash_record_once(state, host).await
        }
    })
    .await;

    if let Err(err) = &result {
        maybe_schedule_helios_restart_for_error(state, host, "contenthash", err);
    }

    result
}

fn decode_varint(bytes: &AlloyBytes) -> Option<(u64, usize)> {
    if bytes.is_empty() {
        return None;
    }

    let mut value: u64 = 0;
    let mut shift = 0;
    let mut index = 0;

    for byte in bytes.iter() {
        let low = (byte & 0x7f) as u64;
        value |= low << shift;
        index += 1;

        if (byte & 0x80) == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }

    if index == 0 || index >= bytes.len() {
        return None;
    }

    Some((value, index))
}

pub async fn resolve_contenthash(
    state: &AppState,
    host: &str,
) -> Result<Option<ResolvedContenthashMetadata>> {
    Ok(match resolve_contenthash_record(state, host).await? {
        ContenthashLookup {
            record: ContenthashRecord::Supported(contenthash),
            resolution,
        } => Some(ResolvedContenthashMetadata::new(contenthash, resolution)),
        ContenthashLookup {
            record:
                ContenthashRecord::Missing
                | ContenthashRecord::UnsupportedCodec(_)
                | ContenthashRecord::Invalid(_),
            ..
        } => None,
    })
}

pub async fn resolve_address(state: &AppState, host: &str) -> Result<Option<Address>> {
    let result = with_lookup_retries(host, "address", || async {
        if host.ends_with(".wei") {
            resolve_wei_address_once(state.ens_provider.as_ref(), host).await
        } else {
            resolve_ens_address_once(state, host).await
        }
    })
    .await;

    if let Err(err) = &result {
        maybe_schedule_helios_restart_for_error(state, host, "address", err);
    }

    result
}

async fn resolve_ens_contenthash_record_once(
    state: &AppState,
    ens_name: &str,
) -> Result<ContenthashLookup> {
    let resolved = resolve_ens_record(
        &state.ens_provider,
        &state.ccip_gateway_client,
        ens_name,
        |node| EnsResolver::contenthashCall { node },
    )
    .await
    .wrap_err("Failed to resolve ENS contenthash via Universal Resolver")?;
    Ok(match resolved {
        Some(EnsRecord { value, resolution }) => ContenthashLookup {
            record: inspect_contenthash(&value),
            resolution,
        },
        None => ContenthashLookup {
            record: ContenthashRecord::Missing,
            resolution: ContenthashResolution::Onchain,
        },
    })
}

async fn resolve_ens_address_once(state: &AppState, ens_name: &str) -> Result<Option<Address>> {
    let resolved = resolve_ens_record(
        &state.ens_provider,
        &state.ccip_gateway_client,
        ens_name,
        |node| EnsResolver::addrCall { node },
    )
    .await
    .wrap_err("Failed to resolve ENS address via Universal Resolver")?;
    Ok(resolved
        .map(|record| record.value)
        .filter(|address| !address.is_zero()))
}

async fn resolve_ens_record<T: SolCall>(
    provider: &DynProvider,
    gateway: &reqwest::Client,
    ens_name: &str,
    inner_call: impl FnOnce(B256) -> T,
) -> Result<Option<EnsRecord<T::Return>>> {
    let resolve_call = build_ens_resolve_call(ens_name, inner_call)?;
    let outcome =
        call_with_offchain_lookup(provider, gateway, resolve_call.abi_encode().into()).await;
    match outcome {
        Ok(outcome) => decode_ens_record::<T>(outcome).map(Some),
        Err(err)
            if err
                .downcast_ref::<ContractError>()
                .is_some_and(|err| is_missing_ens_record(err, &resolve_call.name, T::SELECTOR)) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn build_ens_resolve_call<T: SolCall>(
    ens_name: &str,
    inner_call: impl FnOnce(B256) -> T,
) -> Result<UniversalResolver::resolveCall> {
    // HTTPS hosts can arrive as Punycode. Decode A-labels first without applying
    // IDNA mappings to the ENS name itself, which uses ENSIP-15.
    let ens_name = ens_name.strip_suffix('.').unwrap_or(ens_name);
    let mut decoded = Vec::new();
    for label in ens_name.split('.') {
        if let Some(alabel) = label.strip_prefix("xn--") {
            let label = idna::punycode::decode_to_string(alabel)
                .filter(|label| !label.is_ascii() && !label.contains('.'))
                .ok_or_else(|| eyre::eyre!("Invalid Punycode label in ENS name"))?;
            decoded.push(std::borrow::Cow::Owned(label));
        } else {
            decoded.push(std::borrow::Cow::Borrowed(label));
        }
    }
    let name = ens_normalize::ens_normalize(&decoded.join(".")).wrap_err("Invalid ENS name")?;
    eyre::ensure!(!name.is_empty(), "ENS name cannot be empty");

    // Match Alloy's namehash handling of the emoji presentation selector.
    let name = name.replace('\u{fe0f}', "");
    let mut dns_name = Vec::with_capacity(name.len() + 2);
    for label in name.split('.') {
        eyre::ensure!(!label.is_empty(), "ENS name contains an empty label");
        dns_name.push(u8::try_from(label.len()).wrap_err("ENS label exceeds 255 bytes")?);
        dns_name.extend_from_slice(label.as_bytes());
    }
    dns_name.push(0);
    Ok(UniversalResolver::resolveCall {
        name: dns_name.into(),
        data: inner_call(namehash(&name)).abi_encode().into(),
    })
}

fn decode_ens_record<T: SolCall>(outcome: ResolverCallOutcome) -> Result<EnsRecord<T::Return>> {
    let resolved = UniversalResolver::resolveCall::abi_decode_returns_validate(&outcome.data)
        .wrap_err("Failed to decode Universal Resolver response")?;
    let value = T::abi_decode_returns_validate(&resolved.result)
        .wrap_err("Failed to decode ENS record from Universal Resolver")?;

    Ok(EnsRecord {
        value,
        resolution: if outcome.used_ccip_read {
            ContenthashResolution::CcipRead
        } else {
            ContenthashResolution::Onchain
        },
    })
}

fn is_missing_ens_record(err: &ContractError, name: &AlloyBytes, selector: [u8; 4]) -> bool {
    decode_resolver_error::<ResolverNotFound>(err).is_some_and(|err| err.name == *name)
        || decode_resolver_error::<UnsupportedResolverProfile>(err)
            .is_some_and(|err| err.selector == selector)
}

async fn call_with_offchain_lookup(
    provider: &DynProvider,
    gateway: &reqwest::Client,
    call_data: AlloyBytes,
) -> Result<ResolverCallOutcome> {
    let mut current_call_data = call_data;

    for redirect in 0..=MAX_CCIP_REDIRECTS {
        let tx = TransactionRequest::default()
            .to(UNIVERSAL_RESOLVER_ADDRESS)
            .input(current_call_data.clone().into());

        match provider
            .call(tx)
            .latest()
            .await
            .map_err(ContractError::from)
        {
            Ok(data) => {
                return Ok(ResolverCallOutcome {
                    data,
                    used_ccip_read: redirect != 0,
                });
            }
            Err(err) => {
                let Some(request) = decode_offchain_lookup(&err) else {
                    return Err(err).wrap_err("Resolver call failed");
                };

                validate_offchain_sender(request.sender, UNIVERSAL_RESOLVER_ADDRESS)?;
                if redirect == MAX_CCIP_REDIRECTS {
                    return Err(eyre::eyre!(
                        "Resolver offchain lookup exceeded {MAX_CCIP_REDIRECTS} redirects"
                    ));
                }

                current_call_data = build_callback_call_data(
                    fetch_offchain_lookup_response(gateway, &request).await?,
                    request.callback_selector,
                    &request.extra_data,
                );
            }
        }
    }

    unreachable!("CCIP-read loop must return on success or final error")
}

fn validate_offchain_sender(sender: Address, target: Address) -> Result<()> {
    eyre::ensure!(
        sender == target,
        "CCIP-Read sender does not match the called contract"
    );
    Ok(())
}

fn decode_offchain_lookup(err: &ContractError) -> Option<GatewayRequest> {
    let lookup = decode_resolver_error::<OffchainLookup>(err)?;
    Some(GatewayRequest {
        sender: lookup.sender,
        urls: lookup.urls,
        call_data: lookup.call_data,
        callback_selector: <[u8; 4]>::from(lookup.callback_function),
        extra_data: lookup.extra_data,
    })
}

fn decode_resolver_error<E: SolError>(err: &ContractError) -> Option<E> {
    err.as_decoded_error::<E>().or_else(|| {
        let message = match err {
            ContractError::TransportError(transport) => transport.as_error_resp()?.message.as_ref(),
            _ => return None,
        };
        let revert_data = extract_revert_data_from_message(message)?;
        E::abi_decode_validate(revert_data.as_ref()).ok()
    })
}

fn extract_revert_data_from_message(message: &str) -> Option<AlloyBytes> {
    let revert = message.split("execution reverted:").nth(1)?.trim();
    let revert = revert.strip_prefix("0x").unwrap_or(revert);
    if revert.is_empty() || !revert.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }

    let prefixed = format!("0x{revert}");
    prefixed.parse::<AlloyBytes>().ok()
}

async fn fetch_offchain_lookup_response(
    client: &reqwest::Client,
    request: &GatewayRequest,
) -> Result<AlloyBytes> {
    let mut last_err: Option<Report> = None;

    for url in &request.urls {
        // ENSIP-21 also advertises a local batching URL. This client uses the
        // standard HTTPS gateway fallback rather than issuing the batch locally.
        if url == "x-batch-gateway:true" {
            continue;
        }
        match fetch_offchain_lookup_url(client, url, request).await {
            Ok(response) => return Ok(response),
            Err(err) => last_err = Some(err),
        }
    }

    match last_err {
        Some(err) => Err(err).wrap_err("All CCIP-read gateway URLs failed"),
        None => Err(eyre::eyre!(
            "Offchain lookup returned no HTTPS gateway URLs"
        )),
    }
}

async fn fetch_offchain_lookup_url(
    client: &reqwest::Client,
    url: &str,
    request: &GatewayRequest,
) -> Result<AlloyBytes> {
    let sender_hex = format!("{:#x}", request.sender);
    let data_hex = format!("0x{}", hex::encode(request.call_data.as_ref()));

    // ERC-3668 uses GET only when the URL contains {data}.
    let use_get = url.contains("{data}");
    let expanded = url
        .replace("{sender}", &sender_hex)
        .replace("{data}", &data_hex);
    let url = ccip_gateway::parse_gateway_url(&expanded)?;
    let response = if use_get {
        client
            .get(url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .wrap_err("Failed to fetch CCIP-read gateway URL")?
    } else {
        client
            .post(url)
            .json(&serde_json::json!({
                "sender": sender_hex,
                "data": data_hex,
            }))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .wrap_err("Failed to post CCIP-read gateway request")?
    };

    let status = response.status();
    if !status.is_success() {
        return Err(eyre::eyre!("CCIP-read gateway returned status {status}"));
    }

    let body = ccip_gateway::read_gateway_body(response).await?;
    decode_gateway_response_body(&body)
}

fn decode_gateway_response_body(body: &[u8]) -> Result<AlloyBytes> {
    if body.is_empty() {
        return Err(eyre::eyre!(
            "CCIP-read gateway returned empty response body"
        ));
    }

    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(data) = value.get("data").and_then(|entry| entry.as_str()) {
            return data
                .parse::<AlloyBytes>()
                .wrap_err("CCIP-read gateway JSON response contained invalid hex data");
        }

        if let Some(data) = value.as_str() {
            return data
                .parse::<AlloyBytes>()
                .wrap_err("CCIP-read gateway JSON string contained invalid hex data");
        }
    }

    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.starts_with("0x") {
        return trimmed
            .parse::<AlloyBytes>()
            .wrap_err("CCIP-read gateway response contained invalid hex data");
    }

    Ok(AlloyBytes::from(body.to_vec()))
}

fn build_callback_call_data(
    response: AlloyBytes,
    callback_selector: [u8; 4],
    extra_data: &AlloyBytes,
) -> AlloyBytes {
    let mut data = OffchainLookupCallback::resolveWithProofCall {
        response,
        extra_data: extra_data.clone(),
    }
    .abi_encode();
    data[..4].copy_from_slice(&callback_selector);
    AlloyBytes::from(data)
}

async fn resolve_wei_contenthash_record_once(
    provider: &DynProvider,
    host: &str,
) -> Result<ContenthashLookup> {
    let node = wei_namehash(host);
    let contract = WeiNameService::new(WEI_REGISTRY, provider);
    let contenthash = contract
        .contenthash(node)
        .call()
        .await
        .wrap_err("Failed to resolve .wei contenthash")?;

    Ok(ContenthashLookup {
        record: inspect_contenthash(&contenthash),
        resolution: ContenthashResolution::Onchain,
    })
}

async fn resolve_wei_address_once(provider: &DynProvider, host: &str) -> Result<Option<Address>> {
    let node = wei_namehash(host);
    let contract = WeiNameService::new(WEI_REGISTRY, provider);
    let address = contract
        .addr(node)
        .call()
        .await
        .wrap_err("Failed to resolve .wei address")?;

    Ok((address != Address::ZERO).then_some(address))
}

fn wei_namehash(name: &str) -> B256 {
    let mut trimmed = name;
    if let Some(base) = name.strip_suffix(".wei") {
        trimmed = base;
    }

    let mut node = WEI_NODE;
    if trimmed.is_empty() {
        return node;
    }

    for label in trimmed.rsplit('.') {
        let lower = label
            .chars()
            .map(|ch| {
                if ch.is_ascii_uppercase() {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                }
            })
            .collect::<String>();

        let label_hash = keccak256(lower.as_bytes());
        let mut buffer = [0u8; 64];
        buffer[..32].copy_from_slice(node.as_slice());
        buffer[32..].copy_from_slice(label_hash.as_slice());
        node = keccak256(buffer);
    }

    node
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::providers::{ProviderBuilder, mock::Asserter};
    use cid::{Cid, multihash::Multihash};
    use sha2::{Digest, Sha256};

    fn test_cid(codec: u64, content: &[u8]) -> Cid {
        let hash = Multihash::wrap(0x12, &Sha256::digest(content)).unwrap();
        Cid::new_v1(codec, hash)
    }

    #[test]
    fn gateway_url_uses_local_subdomain_gateway_by_default() {
        let ipfs = ResolvedContenthash::Ipfs("bafyroot".to_string());
        let ipns = ResolvedContenthash::Ipns("example.eth".to_string());
        assert_eq!(
            ipfs.gateway_url(8080, None, "/index.html"),
            "http://bafyroot.ipfs.localhost:8080/index.html"
        );
        assert_eq!(
            ipns.gateway_url(8080, None, "/"),
            "http://127.0.0.1:8080/ipns/example.eth/"
        );
    }

    #[test]
    fn gateway_url_uses_remote_path_gateway_when_configured() {
        let ipfs = ResolvedContenthash::Ipfs("bafyroot".to_string());
        let ipns = ResolvedContenthash::Ipns("example.eth".to_string());
        assert_eq!(
            ipfs.gateway_url(8080, Some("https://ipfs.example.dev/"), "/index.html"),
            "https://ipfs.example.dev/ipfs/bafyroot/index.html"
        );
        assert_eq!(
            ipns.gateway_url(8080, Some("https://ipfs.example.dev"), "/"),
            "https://ipfs.example.dev/ipns/example.eth/"
        );
    }

    #[test]
    fn detects_offline_lookup_failures() {
        assert!(looks_like_offline_lookup_message(
            "error sending request for url (https://rpc.example): Network is unreachable (os error 51)"
        ));
        assert!(looks_like_offline_lookup_message(
            "failed to lookup address information: nodename nor servname provided, or not known"
        ));
        assert!(!looks_like_offline_lookup_message(
            "server returned an error response: error code 1: out of sync: 1774266794 seconds behind"
        ));
    }

    #[test]
    fn detects_retryable_lookup_failures() {
        assert!(looks_like_retryable_lookup_message(
            "error sending request for url (https://rpc.example): Network is unreachable (os error 51)"
        ));
        assert!(looks_like_retryable_lookup_message(
            "server returned an error response: error code 1: out of sync: 120 seconds behind"
        ));
    }

    #[test]
    fn does_not_retry_badly_stale_helios_lookup_failures() {
        assert!(!looks_like_retryable_lookup_message(
            "server returned an error response: error code 1: out of sync: 1774266794 seconds behind"
        ));
    }

    #[test]
    fn extracts_helios_sync_lag_seconds() {
        assert_eq!(
            helios_sync_lag_seconds(
                "server returned an error response: error code 1: out of sync: 1774266794 seconds behind"
            ),
            Some(1774266794)
        );
    }

    #[test]
    fn ignores_non_retryable_lookup_failures() {
        assert!(!looks_like_retryable_lookup_message(
            "failed to resolve ENS contenthash: execution reverted"
        ));
    }

    #[tokio::test]
    async fn retries_transient_lookup_failures_until_success() {
        let mut attempts = 0usize;
        let value = with_lookup_retries_using_delays(
            "ens.eth",
            "contenthash",
            &[0, 0],
            || {
                attempts += 1;
                let attempt = attempts;
                async move {
                    if attempt < 3 {
                        Err(eyre::eyre!(
                            "server returned an error response: error code 1: out of sync: 12 seconds behind"
                        ))
                    } else {
                        Ok(attempt)
                    }
                }
            },
        )
        .await
        .expect("retryable error should eventually succeed");

        assert_eq!(value, 3);
        assert_eq!(attempts, 3);
    }

    #[tokio::test]
    async fn does_not_retry_successful_missing_lookup() {
        let mut attempts = 0usize;
        let result = with_lookup_retries_using_delays("ens.eth", "contenthash", &[0, 0], || {
            attempts += 1;
            async move { Ok(ContenthashRecord::Missing) }
        })
        .await
        .expect("successful lookup should return immediately");

        assert_eq!(result, ContenthashRecord::Missing);
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn does_not_retry_non_retryable_lookup_failure() {
        let mut attempts = 0usize;
        let err = with_lookup_retries_using_delays("ens.eth", "contenthash", &[0, 0], || {
            attempts += 1;
            async move { Err::<(), _>(eyre::eyre!("execution reverted")) }
        })
        .await
        .expect_err("non-retryable error should bubble immediately");

        assert_eq!(attempts, 1);
        assert!(format!("{err:#}").contains("execution reverted"));
    }

    #[tokio::test]
    async fn does_not_retry_badly_stale_helios_lookup_failure() {
        let mut attempts = 0usize;
        let err = with_lookup_retries_using_delays(
            "ens.eth",
            "contenthash",
            &[0, 0],
            || {
                attempts += 1;
                async move {
                    Err::<(), _>(eyre::eyre!(
                        "server returned an error response: error code 1: out of sync: 1774266794 seconds behind"
                    ))
                }
            },
        )
        .await
        .expect_err("badly stale Helios error should bubble immediately");

        assert_eq!(attempts, 1);
        assert!(format!("{err:#}").contains("out of sync"));
    }

    #[test]
    fn ignores_non_network_lookup_failures() {
        assert!(!looks_like_offline_lookup_message(
            "failed to resolve ENS contenthash: execution reverted"
        ));
    }

    #[test]
    fn normalizes_and_encodes_ens_name_for_universal_resolver() {
        let call = build_ens_resolve_call("ScottRepreneur.ETH.", |node| {
            EnsResolver::contenthashCall { node }
        })
        .unwrap();
        assert_eq!(
            hex::encode(&call.name),
            "0e73636f747472657072656e6575720365746800"
        );
        assert_eq!(
            EnsResolver::contenthashCall::abi_decode(&call.data)
                .unwrap()
                .node,
            namehash("scottrepreneur.eth")
        );
        assert!(build_ens_resolve_call("not..eth", |node| EnsResolver::addrCall { node }).is_err());
    }

    #[test]
    fn decodes_browser_punycode_before_ens_normalization() {
        let profile = |node| EnsResolver::contenthashCall { node };
        let ascii = build_ens_resolve_call("xn--caf-dma.eth", profile).unwrap();
        let unicode = build_ens_resolve_call("café.eth", profile).unwrap();
        assert_eq!(ascii.name, unicode.name);
        assert_eq!(ascii.data, unicode.data);
    }

    #[tokio::test]
    async fn uses_canonical_proxy_and_decodes_nested_contenthash() {
        let mock = Asserter::new();
        let provider = ProviderBuilder::new()
            .connect_mocked_client(mock.clone())
            .erased();
        let gateway = build_ccip_gateway_client().unwrap();
        let cid = test_cid(0x70, b"ens-v2-ipfs");
        let contenthash = encode_contenthash(IPFS_CODEC, &cid);
        let outer =
            UniversalResolver::resolveCall::abi_encode_returns(&UniversalResolver::resolveReturn {
                result: EnsResolver::contenthashCall::abi_encode_returns(&contenthash).into(),
                resolver: address!("0x1111111111111111111111111111111111111111"),
            });
        mock.push_success(&AlloyBytes::from(outer));

        let result = resolve_ens_record(&provider, &gateway, "wild.example.eth", |node| {
            EnsResolver::contenthashCall { node }
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            inspect_contenthash(&result.value),
            ContenthashRecord::Supported(ResolvedContenthash::Ipfs(cid.to_string()))
        );
        assert_eq!(result.resolution, ContenthashResolution::Onchain);

        let requests = mock.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method(), "eth_call");
        let params: serde_json::Value =
            serde_json::from_str(requests[0].params().unwrap().get()).unwrap();
        assert_eq!(params[0]["to"], format!("{UNIVERSAL_RESOLVER_ADDRESS:#x}"));
        let input: AlloyBytes = params[0]["input"].as_str().unwrap().parse().unwrap();
        let call = UniversalResolver::resolveCall::abi_decode(&input).unwrap();
        assert_eq!(call.name.as_ref(), b"\x04wild\x07example\x03eth\0");
    }

    #[tokio::test]
    async fn only_typed_missing_record_errors_become_none() {
        let mock = Asserter::new();
        let provider = ProviderBuilder::new()
            .connect_mocked_client(mock.clone())
            .erased();
        let gateway = build_ccip_gateway_client().unwrap();
        let profile = |node| EnsResolver::addrCall { node };
        let name = "not-registered.eth";
        let call = build_ens_resolve_call(name, profile).unwrap();
        let revert = ResolverNotFound { name: call.name }.abi_encode();
        mock.push_failure_msg(format!("execution reverted: 0x{}", hex::encode(revert)));
        assert!(
            resolve_ens_record(&provider, &gateway, name, profile)
                .await
                .unwrap()
                .is_none()
        );

        mock.push_failure_msg("execution reverted");
        assert!(
            resolve_ens_record(&provider, &gateway, name, profile)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_ccip_sender_mismatch_before_requesting_a_gateway() {
        let mock = Asserter::new();
        let provider = ProviderBuilder::new()
            .connect_mocked_client(mock.clone())
            .erased();
        let gateway = build_ccip_gateway_client().unwrap();
        let lookup = OffchainLookup {
            sender: Address::ZERO,
            urls: vec![],
            call_data: AlloyBytes::new(),
            callback_function: [0; 4].into(),
            extra_data: AlloyBytes::new(),
        };
        mock.push_failure_msg(format!(
            "execution reverted: 0x{}",
            hex::encode(lookup.abi_encode())
        ));
        let err = resolve_ens_record(&provider, &gateway, "wild.example.eth", |node| {
            EnsResolver::addrCall { node }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("sender does not match"));
        assert_eq!(mock.take_requests().len(), 1);
    }

    #[tokio::test]
    #[ignore = "requires a live Ethereum mainnet RPC and CCIP-Read gateway"]
    async fn live_ens_v1_and_v2_resolution() {
        let rpc = std::env::var("NEOMIST_TEST_ENS_RPC")
            .unwrap_or_else(|_| "https://ethereum-rpc.publicnode.com".into());
        let provider = ProviderBuilder::new()
            .connect_http(rpc.parse().unwrap())
            .erased();
        let gateway = build_ccip_gateway_client().unwrap();
        let addr_profile = |node| EnsResolver::addrCall { node };
        let contenthash_profile = |node| EnsResolver::contenthashCall { node };

        for name in [
            "vitalik.eth",
            "scottrepreneur.eth",
            "wild.ur.integration-tests.eth",
        ] {
            let record = resolve_ens_record(&provider, &gateway, name, contenthash_profile)
                .await
                .unwrap_or_else(|err| panic!("{name}: {err:#}"))
                .unwrap_or_else(|| panic!("{name}: missing contenthash"));
            assert!(
                matches!(
                    inspect_contenthash(&record.value),
                    ContenthashRecord::Supported(_)
                ),
                "{name}"
            );
        }

        let missing = resolve_ens_record(
            &provider,
            &gateway,
            "neomist-ens-missing-ef704bc1.eth",
            contenthash_profile,
        )
        .await
        .unwrap();
        assert!(missing.is_none());

        let ur = resolve_ens_record(
            &provider,
            &gateway,
            "ur.integration-tests.eth",
            addr_profile,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            ur.value,
            address!("0x2222222222222222222222222222222222222222")
        );

        let offchain =
            resolve_ens_record(&provider, &gateway, "test.offchaindemo.eth", addr_profile)
                .await
                .unwrap_or_else(|err| panic!("CCIP-Read: {err:#}"))
                .unwrap();
        assert_eq!(
            offchain.value,
            address!("0x779981590E7Ccc0CFAe8040Ce7151324747cDb97")
        );
        assert_eq!(offchain.resolution, ContenthashResolution::CcipRead);
    }

    #[test]
    fn decodes_ccip_gateway_json_response() {
        let response = br#"{"data":"0xe3010170122025e45327d2b33f0e65730927f8909865d94cbb9667e4d20c58e1d936afad8046"}"#;
        let bytes = decode_gateway_response_body(response).expect("gateway json should decode");
        assert_eq!(
            hex::encode(bytes.as_ref()),
            "e3010170122025e45327d2b33f0e65730927f8909865d94cbb9667e4d20c58e1d936afad8046"
        );
    }

    #[test]
    fn extracts_offchain_lookup_revert_from_error_message() {
        let message = "execution reverted: 556f1830000000000000000000000000486edc2e94926fd50398e2129089648b8b9e3d3a00000000000000000000000000000000000000000000000000000000000000a00000000000000000000000000000000000000000000000000000000000000140f4d4d2f800000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000026000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000002f68747470733a2f2f6170692e6f7262697465722e686f73742f6c6f6f6b75702f7b73656e6465727d2f7b646174617d000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000e49061b9230000000000000000000000000000000000000000000000000000000000000040000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000140e73636f747472657072656e65757203657468000000000000000000000000000000000000000000000000000000000000000000000000000000000000000024bc1c58d128fee88a347f5c0b4420d61d459c0053d310d3a5c0705ef2b183c14e65fdde8b000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000001600000000000000000000000000000000000000000000000000000000000000040000000000000000000000000486edc2e94926fd50398e2129089648b8b9e3d3a00000000000000000000000000000000000000000000000000000000000000e49061b9230000000000000000000000000000000000000000000000000000000000000040000000000000000000000000000000000000000000000000000000000000008000000000000000000000000000000000000000000000000000000000000000140e73636f747472657072656e65757203657468000000000000000000000000000000000000000000000000000000000000000000000000000000000000000024bc1c58d128fee88a347f5c0b4420d61d459c0053d310d3a5c0705ef2b183c14e65fdde8b0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";
        let revert = extract_revert_data_from_message(message)
            .expect("should recover revert data from message");
        let lookup = OffchainLookup::abi_decode(revert.as_ref())
            .expect("revert data should decode as OffchainLookup");

        assert_eq!(
            format!("{:#x}", lookup.sender),
            "0x486edc2e94926fd50398e2129089648b8b9e3d3a"
        );
        assert_eq!(lookup.urls.len(), 1);
        assert_eq!(
            lookup.urls[0],
            "https://api.orbiter.host/lookup/{sender}/{data}"
        );
    }

    #[test]
    fn decodes_ipfs_contenthash() {
        let cid = test_cid(0x70, b"neomist-ipfs");
        let bytes = encode_contenthash(IPFS_CODEC, &cid);

        assert_eq!(
            decode_contenthash(&bytes),
            Some(ResolvedContenthash::Ipfs(cid.to_string()))
        );
    }

    #[test]
    fn decodes_ipns_contenthash() {
        let cid = test_cid(0x72, b"neomist-ipns");
        let bytes = encode_contenthash(IPNS_CODEC, &cid);

        assert_eq!(
            decode_contenthash(&bytes),
            Some(ResolvedContenthash::Ipns(cid.to_string()))
        );
    }

    #[test]
    fn reports_unsupported_contenthash_codec() {
        let cid = test_cid(0x70, b"neomist-swarm");
        let bytes = encode_contenthash(0xe4, &cid);

        assert_eq!(
            inspect_contenthash(&bytes),
            ContenthashRecord::UnsupportedCodec(0xe4)
        );
    }

    #[test]
    fn reports_invalid_supported_contenthash_payload() {
        let mut bytes = encode_varint(IPFS_CODEC);
        bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

        assert_eq!(
            inspect_contenthash(&AlloyBytes::from(bytes)),
            ContenthashRecord::Invalid("payload is not valid CID data")
        );
    }

    fn encode_contenthash(codec: u64, cid: &Cid) -> AlloyBytes {
        let mut bytes = encode_varint(codec);
        bytes.extend_from_slice(&cid.to_bytes());
        AlloyBytes::from(bytes)
    }

    fn encode_varint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            bytes.push(byte);
            if value == 0 {
                break;
            }
        }
        bytes
    }
}
