//! OBS setup wizard against a mock obs-websocket v5 server.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use streamdelay_config::{Config, KeyMode, SecretStore, Secrets, secret};
use streamdelay_control::{App, AppOptions, Overrides};
use streamdelay_relay::RelayConfig;
use tower::ServiceExt;

const TOKEN: &str = "wizard-token";
const PORT: u16 = 7788;

/// State of the fake OBS.
struct FakeObs {
    service_type: String,
    settings: Value,
    streaming: bool,
    inputs: Vec<String>,
    /// The URL of each browser source.
    urls: std::collections::HashMap<String, String>,
    /// Asks clients for a password (any is accepted, unless `reject_auth`).
    auth: bool,
    /// Refuses the password, as OBS does a wrong one.
    reject_auth: bool,
    /// The authentication each client sent.
    auth_seen: Vec<Option<String>>,
    /// Streaming, but reconnecting after the connection dropped.
    reconnecting: bool,
}

type Shared = Arc<Mutex<FakeObs>>;

async fn ws(State(obs): State<Shared>, up: WebSocketUpgrade) -> Response {
    up.on_upgrade(move |socket| serve(obs, socket))
}

async fn serve(obs: Shared, mut socket: WebSocket) {
    let mut hello = json!({"op": 0, "d": {"obsWebSocketVersion": "5.5.2", "rpcVersion": 1}});
    if obs.lock().unwrap().auth {
        hello["d"]["authentication"] = json!({"challenge": "challenge", "salt": "salt"});
    }
    socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    while let Some(Ok(msg)) = socket.recv().await {
        let Message::Text(text) = msg else { continue };
        let v: Value = serde_json::from_str(&text).unwrap();
        let reply = match v["op"].as_u64() {
            Some(1) => {
                let auth = v["d"]["authentication"].as_str().map(String::from);
                let reject = {
                    let mut o = obs.lock().unwrap();
                    o.auth_seen.push(auth);
                    o.reject_auth
                };
                if reject {
                    // What obs-websocket does with a wrong password.
                    let close = axum::extract::ws::CloseFrame {
                        code: 4009,
                        reason: "Authentication failed.".into(),
                    };
                    let _ = socket.send(Message::Close(Some(close))).await;
                    return;
                }
                json!({"op": 2, "d": {"negotiatedRpcVersion": 1}})
            }
            Some(6) => {
                let d = &v["d"];
                let ty = d["requestType"].as_str().unwrap().to_string();
                let data = respond(&obs, &ty, &d["requestData"]);
                json!({"op": 7, "d": {
                    "requestType": ty,
                    "requestId": d["requestId"],
                    "requestStatus": {"result": true, "code": 100},
                    "responseData": data,
                }})
            }
            _ => continue,
        };
        if socket
            .send(Message::Text(reply.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }
}

fn respond(obs: &Shared, ty: &str, data: &Value) -> Value {
    let mut o = obs.lock().unwrap();
    match ty {
        "GetVersion" => json!({
            "obsVersion": "29.1.3", "obsWebSocketVersion": "5.5.2", "rpcVersion": 1,
            "availableRequests": [], "supportedImageFormats": [], "platform": "linux",
            "platformDescription": "test",
        }),
        "GetStreamStatus" => json!({
            "outputActive": o.streaming, "outputReconnecting": o.reconnecting,
            "outputTimecode": "00:00:00.000", "outputDuration": 0, "outputCongestion": 0.0,
            "outputBytes": 0, "outputSkippedFrames": 0, "outputTotalFrames": 0,
        }),
        "GetStreamServiceSettings" => json!({
            "streamServiceType": o.service_type, "streamServiceSettings": o.settings,
        }),
        "SetStreamServiceSettings" => {
            o.service_type = data["streamServiceType"].as_str().unwrap().into();
            o.settings = data["streamServiceSettings"].clone();
            Value::Null
        }
        "GetInputList" => json!({"inputs": o.inputs.iter().map(|n| json!({
            "inputName": n, "inputUuid": "00000000-0000-0000-0000-000000000001",
            "inputKind": "browser_source", "unversionedInputKind": "browser_source",
        })).collect::<Vec<_>>()}),
        "GetVideoSettings" => json!({
            "fpsNumerator": 60, "fpsDenominator": 1, "baseWidth": 1920, "baseHeight": 1080,
            "outputWidth": 1920, "outputHeight": 1080,
        }),
        "GetCurrentProgramScene" => json!({
            "sceneName": "Game", "sceneUuid": "00000000-0000-0000-0000-000000000002",
            "currentProgramSceneName": "Game",
            "currentProgramSceneUuid": "00000000-0000-0000-0000-000000000002",
        }),
        "CreateInput" => {
            assert_eq!(data["inputKind"], "browser_source");
            assert_eq!(data["sceneName"], "Game");
            assert_eq!(data["inputSettings"]["width"], 1920);
            let name = data["inputName"].as_str().unwrap().to_string();
            let url = data["inputSettings"]["url"].as_str().unwrap().to_string();
            o.inputs.push(name.clone());
            o.urls.insert(name, url);
            json!({"inputUuid": "00000000-0000-0000-0000-000000000003", "sceneItemId": 7})
        }
        "GetInputSettings" => {
            let name = data["inputName"].as_str().unwrap();
            json!({
                "inputSettings": {"url": o.urls.get(name), "width": 1920},
                "inputKind": "browser_source",
            })
        }
        "SetInputSettings" => {
            assert_eq!(data["overlay"], true, "other settings are kept");
            let name = data["inputName"].as_str().unwrap().to_string();
            let url = data["inputSettings"]["url"].as_str().unwrap().to_string();
            o.urls.insert(name, url);
            Value::Null
        }
        other => panic!("unexpected request {other}"),
    }
}

/// Starts a fake OBS with these stream settings; returns it and its port.
async fn spawn_obs(service_type: &str, settings: Value) -> (Shared, u16) {
    let obs: Shared = Arc::new(Mutex::new(FakeObs {
        service_type: service_type.into(),
        settings,
        streaming: false,
        inputs: vec![],
        urls: Default::default(),
        auth: false,
        reject_auth: false,
        auth_seen: vec![],
        reconnecting: false,
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route("/", get(ws)).with_state(obs.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (obs, port)
}

async fn setup() -> (axum::Router, Shared, Arc<Secrets>, tempfile::TempDir) {
    setup_with(
        "rtmp_common",
        json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
    )
    .await
}

async fn setup_with(
    service_type: &str,
    settings: Value,
) -> (axum::Router, Shared, Arc<Secrets>, tempfile::TempDir) {
    setup_with_config(service_type, settings, |_| {}).await
}

async fn setup_with_config(
    service_type: &str,
    settings: Value,
    edit: impl FnOnce(&mut Config),
) -> (axum::Router, Shared, Arc<Secrets>, tempfile::TempDir) {
    let (obs, obs_port) = spawn_obs(service_type, settings).await;

    let relay = streamdelay_relay::start(RelayConfig {
        ingest_bind: "127.0.0.1:0".parse().unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut config = Config::default();
    config.api.token = TOKEN.into();
    config.obs.port = obs_port;
    edit(&mut config);
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(Secrets::new(dir.path(), false));
    // Settings are saved in the same directory (see `saves_fail`).
    let router = streamdelay_control::router_saving_to(
        relay,
        config,
        secrets.clone(),
        PORT,
        dir.path().join("config.toml"),
    );
    (router, obs, secrets, dir)
}

/// From now on, settings cannot be saved in `dir`; secrets still can.
fn saves_fail(dir: &tempfile::TempDir) {
    std::fs::create_dir(dir.path().join("config.toml.tmp")).unwrap();
}

/// The overlay link the dashboard shows.
async fn overlay_link(app: &axum::Router) -> String {
    let (_, cfg) = call(app, "GET", "/api/v1/config", None).await;
    cfg["urls"]["overlay"].as_str().unwrap().to_string()
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{PORT}"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn configure_imports_key_adds_overlay_and_restores() {
    let (app, obs, secrets, _dir) = setup().await;

    let (s, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(status["reachable"], true, "{status}");
    assert_eq!(status["version"], "29.1.3");
    assert_eq!(status["configured"], false);
    assert_eq!(status["current_server"], "Twitch (auto)");

    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"import_key": true, "add_overlay": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["imported_key"], true);
    assert_eq!(r["overlay_added"], true);
    assert_eq!(r["status"]["configured"], true);
    {
        let o = obs.lock().unwrap();
        assert_eq!(o.service_type, "rtmp_custom");
        assert!(
            o.settings["server"]
                .as_str()
                .unwrap()
                .starts_with("rtmp://127.0.0.1:")
        );
        assert_eq!(o.inputs, vec!["Stream Delay Overlay".to_string()]);
    }
    let link = overlay_link(&app).await;
    assert_eq!(obs.lock().unwrap().urls["Stream Delay Overlay"], link);
    // The key moved into stream-delay's secret store, and is never echoed back.
    // For Twitch only.
    let saved: serde_json::Value =
        serde_json::from_str(&secrets.get(secret::DESTINATION_KEY).unwrap()).unwrap();
    assert_eq!(saved["value"], "live_987_secret");
    assert_eq!(saved["for"], "rtmps://live.twitch.tv:443/app");
    assert!(!r.to_string().contains("live_987_secret"));
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    assert_eq!(cfg["destination_key_set"], true);
    // The backup, key included, is a secret.
    assert_eq!(
        cfg["config"]["obs"]["backup"]["service_type"],
        "rtmp_common"
    );
    assert!(cfg["config"]["obs"]["backup"]["settings_json"].is_null());
    assert!(!cfg.to_string().contains("live_987_secret"));
    assert!(
        secrets
            .get(secret::OBS_BACKUP)
            .unwrap()
            .contains("live_987_secret")
    );

    // Running the wizard again is harmless.
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["overlay_added"], false);

    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    {
        let o = obs.lock().unwrap();
        assert_eq!(o.service_type, "rtmp_common");
        assert_eq!(o.settings["service"], "Twitch");
        assert_eq!(o.settings["key"], "live_987_secret");
    }
    assert_eq!(secrets.get(secret::OBS_BACKUP), None);
}

#[tokio::test]
async fn the_key_in_obs_is_only_taken_when_asked() {
    let (app, obs, secrets, _dir) = setup_with_config(
        "rtmp_common",
        json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
        |c| {
            c.destination.service = "custom".into();
            c.destination.url = "rtmp://relay.example/live".into();
        },
    )
    .await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"import_key": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["imported_key"], false);
    assert_eq!(secrets.get(secret::DESTINATION_KEY), None);
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    assert_eq!(
        cfg["config"]["destination"]["url"],
        "rtmp://relay.example/live"
    );
    // Backed up, to be put back.
    assert_ne!(obs.lock().unwrap().settings["key"], "live_987_secret");
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(obs.lock().unwrap().settings["key"], "live_987_secret");
}

#[tokio::test]
async fn a_twitch_key_from_obs_only_goes_to_twitch() {
    // The destination was set to another server; OBS streams to Twitch.
    let (app, _obs, secrets, _dir) = setup_with_config(
        "rtmp_common",
        json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
        |c| {
            c.destination.service = "custom".into();
            c.destination.url = "rtmp://relay.example/live".into();
        },
    )
    .await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"import_key": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["imported_key"], true);
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    assert_eq!(cfg["config"]["destination"]["service"], "twitch", "{cfg}");
    assert_eq!(
        cfg["config"]["destination"]["url"],
        "rtmps://live.twitch.tv/app"
    );
    let saved: Value =
        serde_json::from_str(&secrets.get(secret::DESTINATION_KEY).unwrap()).unwrap();
    assert_eq!(saved["for"], "rtmps://live.twitch.tv:443/app");
}

#[tokio::test]
async fn a_twitch_key_from_obs_goes_to_the_twitch_server_obs_used() {
    // Twitch's automatic server may not get through where the one the streamer
    // picked in OBS does: the key goes to that one, over RTMP or RTMPS as OBS
    // sent it.
    for (service_type, server, url, service) in [
        (
            "rtmp_common",
            "rtmp://fra05.contribute.live-video.net/app",
            "rtmp://fra05.contribute.live-video.net/app",
            "twitch-rtmp",
        ),
        (
            "rtmp_common",
            "rtmps://fra05.contribute.live-video.net/app/{stream_key}",
            "rtmps://fra05.contribute.live-video.net/app",
            "twitch",
        ),
        (
            "rtmp_custom",
            "rtmp://sto01.contribute.live-video.net/app/",
            "rtmp://sto01.contribute.live-video.net/app",
            "twitch-rtmp",
        ),
    ] {
        let (app, _obs, secrets, _dir) = setup_with(
            service_type,
            json!({"service": "Twitch", "server": server, "key": "live_987_secret"}),
        )
        .await;
        let (s, r) = call(
            &app,
            "POST",
            "/api/v1/obs/configure",
            Some(json!({"import_key": true})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{server}: {r}");
        assert_eq!(r["imported_key"], true, "{server}");
        assert!(
            r["message"].as_str().unwrap().contains(url),
            "{server}: {r}"
        );
        let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
        assert_eq!(cfg["config"]["destination"]["url"], url, "{server}");
        assert_eq!(cfg["config"]["destination"]["service"], service, "{server}");
        assert_eq!(cfg["destination_key_set"], true, "{server}");
        let saved: Value =
            serde_json::from_str(&secrets.get(secret::DESTINATION_KEY).unwrap()).unwrap();
        assert_eq!(saved["value"], "live_987_secret", "{server}");
        assert_eq!(saved["for"], url, "{server}");
    }
}

/// A minimal HTTP/1.1 request to a running instance.
async fn http(app: &App, method: &str, path: &str, body: &str) -> (u16, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = app.api_addr;
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        app.config().api.token,
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).await.unwrap();
    let status = resp[9..12].parse().unwrap();
    let json = resp
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
async fn a_twitch_key_in_obs_is_not_moved_in_for_a_command_line_destination() {
    // The settings file names YouTube, with its key; this run streams to Twitch,
    // given on the command line. Moving the Twitch key in would replace
    // YouTube's, for the destination the settings file keeps.
    for dest in [
        "rtmps://ingest.global-contribute.live-video.net/app",
        "rtmps://live.twitch.tv:443/app",
    ] {
        let (obs, obs_port) = spawn_obs(
            "rtmp_common",
            json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut c = Config::default();
        c.api.token = "0123456789abcdef".into();
        c.obs.port = obs_port;
        c.destination.service = "youtube".into();
        c.destination.url = "rtmps://a.rtmps.youtube.com:443/live2".into();
        c.save(&path).unwrap();
        let secrets = Arc::new(Secrets::new(dir.path(), false));
        secrets.set(secret::DESTINATION_KEY, "yt-key-0123").unwrap();
        let app = App::start(AppOptions {
            config_path: Some(path.clone()),
            secrets: secrets.clone(),
            overrides: Overrides {
                ingest: Some("127.0.0.1:0".parse().unwrap()),
                api: Some("127.0.0.1:0".parse().unwrap()),
                destination_url: Some(dest.into()),
                ..Default::default()
            },
        })
        .await
        .unwrap();
        let youtube_key_kept = || {
            let key: Value =
                serde_json::from_str(&secrets.get(secret::DESTINATION_KEY).unwrap()).unwrap();
            assert_eq!(key["value"], "yt-key-0123", "{dest}: {key}");
            assert_eq!(
                key["for"], "rtmps://a.rtmps.youtube.com:443/live2",
                "{dest}"
            );
            let saved = Config::load_or_create(&path).unwrap();
            assert_eq!(saved.destination, c.destination, "{dest}");
        };
        let (s, r) = http(
            &app,
            "POST",
            "/api/v1/obs/configure",
            r#"{"import_key": true, "add_overlay": false}"#,
        )
        .await;
        assert_eq!(s, 409, "{dest}: {r}");
        assert!(r.to_string().contains("STREAMDELAY_KEY"), "{dest}: {r}");
        youtube_key_kept();
        // Nothing changed in OBS either.
        assert_eq!(obs.lock().unwrap().settings["key"], "live_987_secret");
        // Without moving the key in, OBS is set up.
        let (s, r) = http(
            &app,
            "POST",
            "/api/v1/obs/configure",
            r#"{"import_key": false, "add_overlay": false}"#,
        )
        .await;
        assert_eq!(s, 200, "{dest}: {r}");
        assert_eq!(r["imported_key"], false);
        youtube_key_kept();
        app.shutdown().await;
    }
}

#[tokio::test]
async fn custom_server_credentials_stay_out_of_settings_and_diagnostics() {
    let custom = json!({
        "server": "rtmp://ingest.example.net/live", "key": "custom-key-5150",
        "use_auth": true, "username": "streamer", "password": "hunter2-secret",
    });
    let (app, obs, _secrets, _dir) = setup_with("rtmp_custom", custom.clone()).await;
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["imported_key"], false, "not a Twitch key");

    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    let (s, diag) = call(&app, "GET", "/api/v1/diagnostics", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        cfg["config"]["obs"]["backup"]["service_type"],
        "rtmp_custom"
    );
    assert_eq!(
        diag["settings"]["config"]["obs"]["backup"]["service_type"],
        "rtmp_custom"
    );
    for text in [cfg.to_string(), diag.to_string()] {
        assert!(!text.contains("hunter2-secret"), "{text}");
        assert!(!text.contains("custom-key-5150"), "{text}");
    }

    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let o = obs.lock().unwrap();
    assert_eq!(o.service_type, "rtmp_custom");
    assert_eq!(o.settings, custom);
}

#[tokio::test]
async fn saved_password_and_backup_stay_with_their_obs() {
    let (app, home, secrets, _dir) = setup().await;
    home.lock().unwrap().auth = true;
    let home_port = {
        let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
        cfg["config"]["obs"]["port"].as_u64().unwrap()
    };
    let connect = |port: u64, password: &str| json!({"host": "127.0.0.1", "port": port, "password": password});
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(connect(home_port, "obs-pass-1234")),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let sent = home.lock().unwrap().auth_seen.clone();
    assert!(
        sent.iter().all(|a| a.is_some() && *a == sent[0]),
        "{sent:?}"
    );
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["has_backup"], true, "{status}");
    assert_eq!(status["password_saved"], true, "{status}");

    // Another OBS (or whatever listens there) gets neither the saved password...
    let (other, other_port) = spawn_obs(
        "rtmp_common",
        json!({"service": "YouTube - RTMPS", "server": "x", "key": "yt"}),
    )
    .await;
    other.lock().unwrap().auth = true;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(connect(u64::from(other_port), "")),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(other.lock().unwrap().auth_seen, vec![None]);
    // ...which belonged to the previous OBS and is forgotten...
    assert_eq!(secrets.get(secret::OBS_PASSWORD), None);
    assert_eq!(r["password_saved"], false);
    // ...nor the backed-up settings of the first one.
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert!(r["error"].as_str().unwrap().contains("connect to that OBS"));
    assert_eq!(other.lock().unwrap().settings["key"], "yt");

    // Back at the first OBS, the settings go back where they came from.
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(connect(home_port, "obs-pass-1234")),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(home.lock().unwrap().settings["key"], "live_987_secret");
}

#[tokio::test]
async fn an_earlier_stream_delay_address_does_not_replace_the_backup() {
    let (app, obs, secrets, _dir) = setup().await;
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    // stream-delay's port changed since (the one it wanted was taken): OBS still
    // streams to the old address.
    let current = obs.lock().unwrap().settings["server"].clone();
    obs.lock().unwrap().settings = json!({
        "server": "rtmp://127.0.0.1:1/live", "key": "streamdelay", "use_auth": false,
    });
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["configured"], false);
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(obs.lock().unwrap().settings["server"], current);
    assert!(
        secrets
            .get(secret::OBS_BACKUP)
            .unwrap()
            .contains("live_987_secret"),
        "the backup of OBS's own settings was replaced"
    );
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(obs.lock().unwrap().settings["key"], "live_987_secret");
}

#[tokio::test]
async fn an_earlier_address_is_recognized_by_either_key_it_streams_with() {
    const INGEST_KEY: &str = "ingest-key-0123456789abcdef";
    for key in ["streamdelay", INGEST_KEY] {
        let (app, obs, secrets, _dir) = setup_with_config(
            "rtmp_common",
            json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
            |c| c.ingest.key = Some(INGEST_KEY.into()),
        )
        .await;
        let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
        assert_eq!(s, StatusCode::OK, "{r}");
        assert_eq!(obs.lock().unwrap().settings["key"], INGEST_KEY);
        obs.lock().unwrap().settings = json!({
            "server": "rtmp://127.0.0.1:1/live", "key": key, "use_auth": false,
        });
        let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
        assert_eq!(s, StatusCode::OK, "{r}");
        assert!(
            secrets
                .get(secret::OBS_BACKUP)
                .unwrap()
                .contains("live_987_secret"),
            "{key}: the backup of OBS's own settings was replaced"
        );
    }
}

#[tokio::test]
async fn an_obs_on_another_computer_is_not_pointed_at_itself() {
    // stream-delay's RTMP input only listens on this computer (the default).
    let (app, obs, _secrets, _dir) = setup_with_config(
        "rtmp_common",
        json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
        |c| c.obs.host = "192.0.2.10".into(),
    )
    .await;
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert!(
        r["error"]
            .as_str()
            .unwrap()
            .contains("--ingest 0.0.0.0:1935"),
        "{r}"
    );
    assert_eq!(obs.lock().unwrap().service_type, "rtmp_common");
}

#[tokio::test]
async fn refuses_while_obs_is_streaming() {
    let (app, obs, _secrets, _dir) = setup().await;
    obs.lock().unwrap().streaming = true;
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(r["error"].as_str().unwrap().contains("Stop the stream"));
    assert_eq!(obs.lock().unwrap().service_type, "rtmp_common");
}

#[tokio::test]
async fn nothing_is_changed_while_obs_streams_or_reconnects() {
    // Reconnecting after a dropped connection, OBS is still live for viewers.
    let (app, obs, _secrets, _dir) = setup().await;
    obs.lock().unwrap().reconnecting = true;
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["streaming"], true, "{status}");
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert_eq!(obs.lock().unwrap().service_type, "rtmp_common");
    // Set up while off air; then the backup is not put back while live either.
    obs.lock().unwrap().reconnecting = false;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    for (streaming, reconnecting) in [(true, false), (false, true)] {
        let before = {
            let mut o = obs.lock().unwrap();
            (o.streaming, o.reconnecting) = (streaming, reconnecting);
            o.settings.clone()
        };
        let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
        assert_eq!(s, StatusCode::CONFLICT, "{r}");
        assert!(
            r["error"].as_str().unwrap().contains("Stop the stream"),
            "{r}"
        );
        assert_eq!(obs.lock().unwrap().settings, before);
    }
}

#[tokio::test]
async fn a_wrong_obs_password_is_said_to_be_one() {
    let (app, obs, _secrets, _dir) = setup().await;
    {
        let mut o = obs.lock().unwrap();
        o.auth = true;
        o.reject_auth = true;
    }
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    let port = cfg["config"]["obs"]["port"].as_u64().unwrap();
    let body = json!({"host": "127.0.0.1", "port": port, "password": "not-it"});
    let (s, r) = call(&app, "POST", "/api/v1/obs/connect", Some(body)).await;
    assert_ne!(s, StatusCode::OK, "{r}");
    assert!(
        r["error"]
            .as_str()
            .unwrap()
            .contains("rejected the WebSocket password"),
        "{r}"
    );
}

#[tokio::test]
async fn unreachable_obs_is_reported_not_fatal() {
    let (app, _obs, _secrets, _dir) = setup().await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(json!({"host": "127.0.0.1", "port": 1, "password": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY);
    assert!(r["error"].as_str().unwrap().contains("WebSocket"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_wizard_steps_never_mix_up_two_obs() {
    let (app, a, secrets, _dir) = setup().await;
    let (b, b_port) = spawn_obs(
        "rtmp_common",
        json!({"service": "Twitch", "server": "auto", "key": "live_2_other"}),
    )
    .await;
    a.lock().unwrap().auth = true;
    b.lock().unwrap().auth = true;
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    let a_port = cfg["config"]["obs"]["port"].as_u64().unwrap();
    let b_port = u64::from(b_port);
    let connect = |port: u64, password: &str| json!({"host": "127.0.0.1", "port": port, "password": password});
    // What each OBS receives when given its own password.
    call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(connect(b_port, "pass-b")),
    )
    .await;
    call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(connect(a_port, "pass-a")),
    )
    .await;
    let auth_a = a.lock().unwrap().auth_seen.last().cloned().unwrap();
    let auth_b = b.lock().unwrap().auth_seen.last().cloned().unwrap();
    assert_ne!(auth_a, auth_b);

    for _ in 0..20 {
        let (ra, rb) = tokio::join!(
            call(
                &app,
                "POST",
                "/api/v1/obs/connect",
                Some(connect(a_port, "pass-a"))
            ),
            call(
                &app,
                "POST",
                "/api/v1/obs/connect",
                Some(connect(b_port, "pass-b"))
            ),
        );
        assert_eq!(ra.0, StatusCode::OK, "{}", ra.1);
        assert_eq!(rb.0, StatusCode::OK, "{}", rb.1);
        // Whichever OBS the settings name now gets its own password.
        let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
        let port = cfg["config"]["obs"]["port"].as_u64().unwrap();
        let (s, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(status["reachable"], true, "{status}");
        let (obs, want) = if port == a_port {
            (&a, &auth_a)
        } else {
            (&b, &auth_b)
        };
        assert_eq!(obs.lock().unwrap().auth_seen.last().unwrap(), want);
        let saved: Value =
            serde_json::from_str(&secrets.get(secret::OBS_PASSWORD).unwrap()).unwrap();
        assert_eq!(saved["for"], format!("127.0.0.1:{port}"));
    }
}

#[tokio::test]
async fn an_overlay_source_with_an_old_address_is_repaired() {
    let (app, obs, _secrets, _dir) = setup().await;
    {
        let mut o = obs.lock().unwrap();
        o.inputs.push("Stream Delay Overlay".into());
        o.urls.insert(
            "Stream Delay Overlay".into(),
            "http://127.0.0.1:1/overlay?token=old".into(),
        );
    }
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["overlay_added"], false);
    assert!(
        r["message"]
            .as_str()
            .unwrap()
            .contains("Updated the address"),
        "{r}"
    );
    assert_eq!(obs.lock().unwrap().inputs.len(), 1);
    let link = overlay_link(&app).await;
    assert_eq!(obs.lock().unwrap().urls["Stream Delay Overlay"], link);
}

#[tokio::test]
async fn an_obs_on_another_computer_gets_no_overlay_it_cannot_load() {
    let (obs, obs_port) = spawn_obs("rtmp_common", json!({"service": "Twitch", "key": "k"})).await;
    // The RTMP input takes streams from the network; the web pages do not.
    let relay = streamdelay_relay::start(RelayConfig {
        ingest_bind: "0.0.0.0:0".parse().unwrap(),
        ingest_key: Some("ingest-key-0123456789".into()),
        ..Default::default()
    })
    .await
    .unwrap();
    let mut config = Config::default();
    config.api.token = TOKEN.into();
    config.ingest.key = Some("ingest-key-0123456789".into());
    config.obs.host = "192.0.2.10".into();
    config.obs.port = obs_port;
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(Secrets::new(dir.path(), false));
    let app = streamdelay_control::router(relay, config, secrets, PORT);
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert!(r["error"].as_str().unwrap().contains("--allow-lan"), "{r}");
    assert_eq!(obs.lock().unwrap().service_type, "rtmp_common");
}

#[tokio::test]
async fn a_failed_save_keeps_the_saved_obs_password() {
    let (app, home, secrets, dir) = setup().await;
    home.lock().unwrap().auth = true;
    let home_port = {
        let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
        cfg["config"]["obs"]["port"].as_u64().unwrap()
    };
    let connect = |port: u64, password: &str| json!({"host": "127.0.0.1", "port": port, "password": password});
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/connect",
        Some(connect(home_port, "pass-a-1234")),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let saved = secrets.get(secret::OBS_PASSWORD).unwrap();

    saves_fail(&dir);
    let (_, other_port) = spawn_obs("rtmp_common", json!({})).await;
    // Another OBS with its own password, and one without.
    for password in ["pass-b-5678", ""] {
        let (s, r) = call(
            &app,
            "POST",
            "/api/v1/obs/connect",
            Some(connect(u64::from(other_port), password)),
        )
        .await;
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{r}");
        assert!(
            r["error"].as_str().unwrap().contains("nothing was changed"),
            "{r}"
        );
        assert_eq!(
            secrets.get(secret::OBS_PASSWORD).as_deref(),
            Some(saved.as_str())
        );
        let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
        assert_eq!(cfg["config"]["obs"]["port"].as_u64(), Some(home_port));
    }
}

#[tokio::test]
async fn a_failed_save_keeps_obs_and_its_backup_as_they_were() {
    let (app, obs, secrets, dir) = setup().await;
    saves_fail(&dir);
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{r}");
    assert_eq!(secrets.get(secret::OBS_BACKUP), None);
    assert_eq!(secrets.get(secret::DESTINATION_KEY), None);
    assert_eq!(obs.lock().unwrap().service_type, "rtmp_common");
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    assert!(cfg["config"]["obs"]["backup"].is_null());
}

#[tokio::test]
async fn a_restore_that_cannot_be_saved_keeps_the_backup_to_try_again() {
    let (app, obs, secrets, dir) = setup().await;
    let (s, r) = call(&app, "POST", "/api/v1/obs/configure", Some(json!({}))).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    saves_fail(&dir);
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{r}");
    assert!(r["error"].as_str().unwrap().contains("try again"), "{r}");
    // OBS has its settings back; the backup is still there, and still named.
    assert_eq!(obs.lock().unwrap().settings["key"], "live_987_secret");
    assert!(secrets.get(secret::OBS_BACKUP).is_some());
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    assert!(cfg["config"]["obs"]["backup"].is_object());

    std::fs::remove_dir(dir.path().join("config.toml.tmp")).unwrap();
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(obs.lock().unwrap().settings["key"], "live_987_secret");
    assert_eq!(secrets.get(secret::OBS_BACKUP), None);
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    assert!(cfg["config"]["obs"]["backup"].is_null());
}

/// OBS set up for YouTube with its own key, and stream-delay forwarding the key
/// OBS streams with (passthrough) to that destination.
async fn passthrough_to_youtube() -> (axum::Router, Shared, Arc<Secrets>, tempfile::TempDir) {
    setup_with_config(
        "rtmp_custom",
        json!({"server": "rtmp://a.rtmp.youtube.com/live2", "key": "yt-key-2468", "use_auth": false}),
        |c| {
            c.destination.service = "custom".into();
            c.destination.url = "rtmp://a.rtmp.youtube.com/live2".into();
            c.destination.key_mode = KeyMode::Passthrough;
        },
    )
    .await
}

#[tokio::test]
async fn with_passthrough_obs_keeps_its_own_stream_key() {
    // stream-delay forwards the key OBS streams with: stream-delay's own key in
    // its place would go to the destination, which would refuse the stream.
    let (app, obs, _secrets, _dir) = passthrough_to_youtube().await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"import_key": false, "add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["status"]["configured"], true, "{r}");
    let o = obs.lock().unwrap();
    assert!(
        o.settings["server"]
            .as_str()
            .unwrap()
            .starts_with("rtmp://127.0.0.1:"),
        "{}",
        o.settings
    );
    assert_eq!(o.settings["key"], "yt-key-2468");
}

#[tokio::test]
async fn with_passthrough_an_earlier_address_does_not_replace_the_backup() {
    let (app, obs, secrets, _dir) = passthrough_to_youtube().await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    let current = obs.lock().unwrap().settings["server"].clone();
    // stream-delay's port changed since: OBS streams to the old address, with
    // the key it forwards.
    obs.lock().unwrap().settings = json!({
        "server": "rtmp://127.0.0.1:1/live", "key": "yt-key-2468", "use_auth": false,
    });
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["configured"], false);
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    {
        let o = obs.lock().unwrap();
        assert_eq!(o.settings["server"], current);
        assert_eq!(o.settings["key"], "yt-key-2468");
    }
    assert!(
        secrets
            .get(secret::OBS_BACKUP)
            .unwrap()
            .contains("a.rtmp.youtube.com"),
        "the backup of OBS's own settings was replaced"
    );
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        obs.lock().unwrap().settings["server"],
        "rtmp://a.rtmp.youtube.com/live2"
    );
}

#[tokio::test]
async fn obs_with_an_old_ingest_key_is_given_the_current_one() {
    // Set up before an ingest key was required: OBS streams to the right
    // address with stream-delay's key for this computer only.
    const INGEST_KEY: &str = "ingest-key-0123456789abcdef";
    let (app, obs, secrets, _dir) = setup_with_config(
        "rtmp_common",
        json!({"service": "Twitch", "server": "auto", "key": "live_987_secret"}),
        |c| c.ingest.key = Some(INGEST_KEY.into()),
    )
    .await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    obs.lock().unwrap().settings["key"] = json!("streamdelay");
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["configured"], false, "its key is refused");
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["status"]["configured"], true, "{r}");
    assert_eq!(obs.lock().unwrap().settings["key"], INGEST_KEY);
    assert!(
        secrets
            .get(secret::OBS_BACKUP)
            .unwrap()
            .contains("live_987_secret"),
        "the backup of OBS's own settings was replaced"
    );
}

#[tokio::test]
async fn with_passthrough_obs_without_a_key_of_its_own_is_left_alone() {
    // Nothing to forward: OBS has no key, or only one of stream-delay's own
    // (the key for this computer, or the ingest key where one is required).
    const INGEST_KEY: &str = "ingest-key-0123456789abcdef";
    for (key, ingest_key) in [
        ("", None),
        ("streamdelay", None),
        ("streamdelay", Some(INGEST_KEY)),
        (INGEST_KEY, Some(INGEST_KEY)),
    ] {
        let (app, obs, secrets, _dir) = setup_with_config(
            "rtmp_custom",
            json!({"server": "rtmp://a.rtmp.youtube.com/live2", "key": key, "use_auth": false}),
            |c| {
                c.destination.key_mode = KeyMode::Passthrough;
                c.ingest.key = ingest_key.map(String::from);
            },
        )
        .await;
        let before = obs.lock().unwrap().settings.clone();
        let (s, r) = call(
            &app,
            "POST",
            "/api/v1/obs/configure",
            Some(json!({"add_overlay": false})),
        )
        .await;
        assert_eq!(s, StatusCode::CONFLICT, "{key:?}: {r}");
        assert_eq!(obs.lock().unwrap().settings, before, "{key:?}");
        assert_eq!(secrets.get(secret::OBS_BACKUP), None, "{key:?}");
    }
}

#[tokio::test]
async fn with_passthrough_and_an_ingest_key_obs_is_left_alone() {
    // OBS must stream with the ingest key, and passthrough forwards the key OBS
    // streams with: its own key is refused, and the ingest key would go to the
    // destination. Nothing is changed, and the reason given.
    const INGEST_KEY: &str = "ingest-key-0123456789abcdef";
    let (app, obs, secrets, _dir) = setup_with_config(
        "rtmp_custom",
        json!({"server": "rtmp://a.rtmp.youtube.com/live2", "key": "yt-key-2468", "use_auth": false}),
        |c| {
            c.destination.service = "custom".into();
            c.destination.url = "rtmp://a.rtmp.youtube.com/live2".into();
            c.destination.key_mode = KeyMode::Passthrough;
            c.ingest.key = Some(INGEST_KEY.into());
        },
    )
    .await;
    let before = obs.lock().unwrap().settings.clone();
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{r}");
    assert!(r["error"].as_str().unwrap().contains("ingest key"), "{r}");
    assert_eq!(obs.lock().unwrap().settings, before);
    assert_eq!(secrets.get(secret::OBS_BACKUP), None);
    // Pointed at stream-delay by hand with its own key, which is refused
    // there: not set up. With the ingest key it is.
    let (_, cfg) = call(&app, "GET", "/api/v1/config", None).await;
    let server = cfg["urls"]["obs_server"].as_str().unwrap().to_string();
    obs.lock().unwrap().settings =
        json!({"server": server, "key": "yt-key-2468", "use_auth": false});
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["configured"], false, "{status}");
    obs.lock().unwrap().settings["key"] = json!(INGEST_KEY);
    let (_, status) = call(&app, "GET", "/api/v1/obs/status", None).await;
    assert_eq!(status["configured"], true, "{status}");
}

#[tokio::test]
async fn an_rtmp_server_of_its_own_on_this_computer_is_backed_up() {
    // Not stream-delay: another server on this computer, on application
    // `live` too, which OBS streamed to before its first set-up.
    let (app, obs, secrets, _dir) = setup_with(
        "rtmp_custom",
        json!({"server": "rtmp://127.0.0.1:1/live", "key": "own-server-key", "use_auth": false}),
    )
    .await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert!(
        secrets
            .get(secret::OBS_BACKUP)
            .is_some_and(|b| b.contains("own-server-key")),
        "not backed up"
    );
    let (s, r) = call(&app, "POST", "/api/v1/obs/restore", None).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(
        obs.lock().unwrap().settings["server"],
        "rtmp://127.0.0.1:1/live"
    );
}

#[tokio::test]
async fn a_server_on_this_computer_for_another_application_is_obs_s_own() {
    // Set up and backed up; then the streamer pointed OBS at another server on
    // this computer themselves. Setting up again backs that up instead.
    let (app, obs, secrets, _dir) = setup().await;
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    obs.lock().unwrap().settings = json!({
        "server": "rtmp://127.0.0.1:1/other", "key": "other-key", "use_auth": false,
    });
    let (s, r) = call(
        &app,
        "POST",
        "/api/v1/obs/configure",
        Some(json!({"add_overlay": false})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert!(
        secrets
            .get(secret::OBS_BACKUP)
            .is_some_and(|b| b.contains("other-key")),
        "OBS's own settings were not backed up"
    );
}
