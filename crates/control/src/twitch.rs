//! Twitch's ingest servers, for choosing one by hand.
//!
//! Twitch's automatic address (`live.twitch.tv`) sends a stream to the server
//! Twitch picks, which some networks cannot reach while another server works.
//! The list is Twitch's own, the one OBS offers: fetched when the dashboard asks
//! for it, and kept for an hour.

use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use streamdelay_relay::RtmpUrl;
use streamdelay_rtmp::url::{TWITCH_DOMAINS, in_domain};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tracing::{info, warn};

use crate::AppState;
use crate::routes::ApiError;

/// Twitch's public list of ingest servers.
const LIST_HOST: &str = "ingest.twitch.tv";
const LIST_PATH: &str = "/ingests";
/// The whole request, connecting included.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The list is about 20 KB.
const MAX_LIST_BYTES: usize = 1024 * 1024;
const KEEP_FOR: Duration = Duration::from_secs(60 * 60);

pub(crate) fn routes() -> Router<AppState> {
    Router::new().route("/api/v1/twitch/servers", get(servers))
}

/// One of Twitch's ingest servers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Server {
    /// As Twitch names it, for example "Europe: Germany, Frankfurt (5)".
    pub name: String,
    /// Over RTMPS, for example `rtmps://fra05.contribute.live-video.net/app`.
    pub rtmps: Option<String>,
    /// Over RTMP, for example `rtmp://fra05.contribute.live-video.net/app`.
    pub rtmp: Option<String>,
}

#[derive(Debug, Serialize)]
struct Servers {
    servers: Vec<Server>,
}

/// The list, fetched at most once at a time, and kept for [`KEEP_FOR`].
static CACHE: Mutex<Option<(Instant, Vec<Server>)>> = Mutex::const_new(None);

async fn servers(State(_): State<AppState>) -> Result<Json<Servers>, ApiError> {
    let mut cache = CACHE.lock().await;
    if let Some((at, servers)) = &*cache
        && at.elapsed() < KEEP_FOR
    {
        return Ok(Json(Servers {
            servers: servers.clone(),
        }));
    }
    let fetched = tokio::time::timeout(FETCH_TIMEOUT, fetch(LIST_HOST, LIST_PATH))
        .await
        .unwrap_or_else(|_| Err("timed out".into()));
    let servers = fetched.and_then(|body| {
        let servers = parse_list(&body)?;
        if servers.is_empty() {
            return Err("it names no servers".into());
        }
        Ok(servers)
    });
    match servers {
        Ok(servers) => {
            info!("fetched Twitch's list of {} ingest servers", servers.len());
            *cache = Some((Instant::now(), servers.clone()));
            Ok(Json(Servers { servers }))
        }
        Err(e) => {
            warn!("could not fetch Twitch's ingest servers: {e}");
            Err(ApiError(
                StatusCode::BAD_GATEWAY,
                format!(
                    "Could not get Twitch's list of servers from {LIST_HOST} ({e}). \
                     You can paste a server address into Server URL instead."
                ),
            ))
        }
    }
}

/// GETs `path` from `host` over HTTPS, with the relay's TLS settings.
async fn fetch(host: &'static str, path: &'static str) -> Result<Vec<u8>, String> {
    let tcp = TcpStream::connect((host, 443))
        .await
        .map_err(|e| format!("could not connect: {e}"))?;
    let name = ServerName::try_from(host).map_err(|e| e.to_string())?;
    let tls = TlsConnector::from(streamdelay_relay::tls_config())
        .connect(name, tcp)
        .await
        .map_err(|e| format!("secure connection failed: {e}"))?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(|e| e.to_string())?;
    // Ends when the response has been read and `sender` is dropped.
    tokio::spawn(conn);
    let req = Request::get(path)
        .header(header::HOST, host)
        .header(header::ACCEPT, "application/json")
        .header(
            header::USER_AGENT,
            concat!("stream-delay/", env!("CARGO_PKG_VERSION")),
        )
        .body(Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    if resp.status() != StatusCode::OK {
        return Err(format!("it answered {}", resp.status()));
    }
    let body = Limited::new(resp.into_body(), MAX_LIST_BYTES)
        .collect()
        .await
        .map_err(|e| format!("reading the list failed: {e}"))?;
    Ok(body.to_bytes().to_vec())
}

#[derive(Deserialize)]
struct List {
    ingests: Vec<Ingest>,
}

#[derive(Deserialize)]
struct Ingest {
    name: String,
    #[serde(default)]
    url_template: String,
    #[serde(default)]
    url_template_secure: String,
    /// 0 for servers Twitch has taken out of service.
    #[serde(default = "available")]
    availability: f64,
}

fn available() -> f64 {
    1.0
}

/// Twitch's list, without servers out of service or addresses that are not
/// Twitch's, sorted by name.
pub(crate) fn parse_list(body: &[u8]) -> Result<Vec<Server>, String> {
    let list: List =
        serde_json::from_slice(body).map_err(|e| format!("its list could not be read: {e}"))?;
    let mut servers: Vec<Server> = list
        .ingests
        .into_iter()
        .filter(|i| i.availability > 0.0)
        .filter_map(|i| {
            let rtmps = server_url(&i.url_template_secure).filter(|u| u.starts_with("rtmps://"));
            let rtmp = server_url(&i.url_template).filter(|u| u.starts_with("rtmp://"));
            let name: String = i
                .name
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect();
            (rtmps.is_some() || rtmp.is_some()).then_some(Server { name, rtmps, rtmp })
        })
        .collect();
    servers.sort_by(|a, b| a.name.cmp(&b.name));
    servers.dedup_by(|a, b| a.rtmps == b.rtmps && a.rtmp == b.rtmp);
    Ok(servers)
}

/// A Twitch ingest server's address as stream-delay saves it
/// (`rtmps://fra05.contribute.live-video.net/app`), from the forms Twitch and
/// OBS write it in (`…/app/{stream_key}`, `…/app/`). None for anything else: a
/// server that is not Twitch's, `auto`, or an address with a stream key or a
/// query in it.
pub(crate) fn server_url(server: &str) -> Option<String> {
    let server = server.trim();
    let server = server.strip_suffix("/{stream_key}").unwrap_or(server);
    let url = RtmpUrl::parse(server.trim_end_matches('/')).ok()?;
    let host = url.host.to_ascii_lowercase();
    let twitch = TWITCH_DOMAINS.iter().any(|d| in_domain(&host, d));
    (twitch && url.app == "app" && url.stream_key.is_none()).then_some(url.tc_url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn twitch_addresses_are_taken_in_every_form_they_come_in() {
        for (given, saved) in [
            (
                "rtmp://fra05.contribute.live-video.net/app/{stream_key}",
                "rtmp://fra05.contribute.live-video.net/app",
            ),
            (
                "rtmps://fra05.contribute.live-video.net/app/{stream_key}",
                "rtmps://fra05.contribute.live-video.net/app",
            ),
            (
                "rtmp://fra05.contribute.live-video.net/app/",
                "rtmp://fra05.contribute.live-video.net/app",
            ),
            (
                " rtmps://live.twitch.tv:443/app ",
                "rtmps://live.twitch.tv/app",
            ),
            (
                "rtmps://ingest.global-contribute.live-video.net/app",
                "rtmps://ingest.global-contribute.live-video.net/app",
            ),
        ] {
            assert_eq!(server_url(given).as_deref(), Some(saved), "{given}");
        }
        for other in [
            "auto",
            "",
            "rtmp://ingest.example.com/app",
            "rtmp://live.twitch.tv.example.com/app",
            "rtmp://nottwitch.tv/app",
            "rtmp://live.twitch.tv@evil.example/app",
            // A key or a query in the address.
            "rtmp://fra05.contribute.live-video.net/app/live_123_abc",
            "rtmp://fra05.contribute.live-video.net/app?key=live_123_abc",
            "rtmp://fra05.contribute.live-video.net/other",
            "https://fra05.contribute.live-video.net/app",
        ] {
            assert_eq!(server_url(other), None, "{other}");
        }
    }

    #[test]
    fn twitch_s_list_is_read_sorted_and_without_servers_out_of_service() {
        let body = br#"{"_id": 1, "ingests": [
            {"_id": 3, "availability": 1.0, "default": false, "id": 3,
             "name": "Europe: Sweden, Stockholm (1)", "priority": 2,
             "url_template": "rtmp://sto01.contribute.live-video.net/app/{stream_key}",
             "url_template_secure": "rtmps://sto01.contribute.live-video.net/app/{stream_key}"},
            {"_id": 1, "availability": 1.0, "default": false, "id": 1,
             "name": "Europe: Germany, Frankfurt (5)", "priority": 1,
             "url_template": "rtmp://fra05.contribute.live-video.net/app/{stream_key}",
             "url_template_secure": "rtmps://fra05.contribute.live-video.net/app/{stream_key}"},
            {"_id": 2, "availability": 0.0, "name": "Gone",
             "url_template": "rtmp://gone01.contribute.live-video.net/app/{stream_key}",
             "url_template_secure": "rtmps://gone01.contribute.live-video.net/app/{stream_key}"},
            {"_id": 4, "availability": 1.0, "name": "Not Twitch\u0007",
             "url_template": "rtmp://ingest.example.com/app/{stream_key}"},
            {"_id": 5, "availability": 1.0, "name": "Only RTMP",
             "url_template": "rtmp://old01.contribute.live-video.net/app/{stream_key}"}
        ]}"#;
        let servers = parse_list(body).unwrap();
        assert_eq!(
            servers,
            vec![
                Server {
                    name: "Europe: Germany, Frankfurt (5)".into(),
                    rtmps: Some("rtmps://fra05.contribute.live-video.net/app".into()),
                    rtmp: Some("rtmp://fra05.contribute.live-video.net/app".into()),
                },
                Server {
                    name: "Europe: Sweden, Stockholm (1)".into(),
                    rtmps: Some("rtmps://sto01.contribute.live-video.net/app".into()),
                    rtmp: Some("rtmp://sto01.contribute.live-video.net/app".into()),
                },
                Server {
                    name: "Only RTMP".into(),
                    rtmps: None,
                    rtmp: Some("rtmp://old01.contribute.live-video.net/app".into()),
                },
            ]
        );
        assert!(parse_list(b"<html>").is_err());
        assert!(parse_list(br#"{"ingests": []}"#).unwrap().is_empty());
    }
}
