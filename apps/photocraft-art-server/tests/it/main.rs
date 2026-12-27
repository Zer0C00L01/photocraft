use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::routing::put;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;

use photocraft_art_server::auth::mint_session_token;
use photocraft_art_server::routes::{CreateSessionResponse, ExportResponse};
use photocraft_art_server::svg_edit::{EditOp, EditState, apply_edits};
use photocraft_art_server::{AppState, Config, FontRegistry, build_router};

/// Realistic Jam 4 Apparel prepared `.editable.svg` snippet matching `GF_T0424_17.editable.svg`.
const SAMPLE_EDITABLE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" version="1.1" width="612" height="792" viewBox="0 0 612 792">
  <g>
    <rect x="60" y="200" width="492" height="360" rx="20" fill="#2d2a26" data-color="color-3" data-label="Color 3 (#2d2a26)" />
    <path d="M100 240 H512 V310 H100 Z" fill="#ffae60" data-color="color-2" data-label="Color 2 (#ffae60)" />
    <text fill="#fffffe" xml:space="preserve" transform="matrix(1 0 0 1 0 792)" font-size="96" font-family="sans-serif" data-slot="sports" data-label="SPORTS" data-color="color-1"><tspan y="-420" x="120 180 240 300 360 420">SPORTS</tspan></text>
    <text fill="#fffffe" xml:space="preserve" transform="matrix(1 0 0 1 0 792)" font-size="72" font-family="sans-serif" data-slot="camp" data-label="Camp" data-color="color-1"><tspan y="-310" x="210 260 310 360">Camp</tspan></text>
  </g>
</svg>"##;

fn shared_fonts() -> Arc<FontRegistry> {
    static FONTS: std::sync::OnceLock<Arc<FontRegistry>> = std::sync::OnceLock::new();
    Arc::clone(FONTS.get_or_init(|| Arc::new(FontRegistry::load(None))))
}

async fn spawn_test_server(config: Config) -> (SocketAddr, AppState) {
    let state = AppState::new(config, shared_fonts());
    let app = build_router(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (addr, state)
}

#[test]
fn svg_edits_and_undo_redo_reset() {
    let mut state = EditState::new(vec![]);
    assert!(!state.can_undo());
    assert!(!state.can_redo());

    state.apply(EditOp::SetText { slot: "sports".into(), text: "HOCKEY".into() }).expect("set_text");
    state
        .apply(EditOp::SetFont {
            slot: "sports".into(),
            font_family: "Liberation Sans".into(),
            font_size: Some(110.0),
            font_weight: Some("700".into()),
            font_style: None,
        })
        .expect("set_font");
    state.apply(EditOp::SetColor { color_id: Some("color-2".into()), slot: None, hex: "#11aa22".into(), attr: None }).expect("set_color palette");
    state.apply(EditOp::SetColor { color_id: None, slot: Some("camp".into()), hex: "#ff00ff".into(), attr: None }).expect("set_color slot");
    state.apply(EditOp::SetVisibility { target: "camp".into(), visible: false }).expect("set_visibility");
    state.apply(EditOp::SetTransform { target: "sports".into(), dx: 12.5, dy: -8.0, scale: Some(1.15), rotation: Some(5.0) }).expect("set_transform");

    let edited = apply_edits(SAMPLE_EDITABLE_SVG, state.ops()).expect("apply_edits");
    assert!(edited.contains(">HOCKEY<"), "text slot updated: {edited}");
    assert!(!edited.contains(">SPORTS<"), "old text removed");
    assert!(edited.contains(r#"x="120""#), "per-character tspan x list collapsed to anchor");
    assert!(edited.contains(r#"font-family="Liberation Sans""#));
    assert!(edited.contains(r#"font-size="110.00""#));
    assert!(edited.contains(r##"fill="#11aa22""##));
    assert!(edited.contains(r##"fill="#ff00ff""##));
    assert!(edited.contains(r#"display="none""#));
    assert!(edited.contains("translate(12.500 -8.000) rotate(5.000) scale(1.1500) matrix(1 0 0 1 0 792)"));

    // Undo / Redo / Reset
    assert!(state.can_undo());
    assert!(state.undo());
    assert!(state.can_redo());
    let after_undo = apply_edits(SAMPLE_EDITABLE_SVG, state.ops()).expect("after_undo");
    assert!(!after_undo.contains("translate(12.500"));

    assert!(state.redo());
    let after_redo = apply_edits(SAMPLE_EDITABLE_SVG, state.ops()).expect("after_redo");
    assert!(after_redo.contains("translate(12.500"));

    assert!(state.reset());
    assert!(state.ops().is_empty());
    let after_reset = apply_edits(SAMPLE_EDITABLE_SVG, state.ops()).expect("after_reset");
    assert!(after_reset.contains(">SPORTS<"));
    // Even reset is undoable!
    assert!(state.undo());
    assert!(!state.ops().is_empty());
}

#[tokio::test]
async fn auth_rejects_missing_expired_wrong_session_and_tampered_tokens() {
    let config = Config::for_test("top-secret-api-key");
    let jwt_secret = config.jwt_secret.clone();
    let (addr, _state) = spawn_test_server(config).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");

    // Healthz is open and reports version 0.24.6-dtf
    let health: Value = client.get(format!("{base}/healthz")).send().await.expect("healthz").json().await.expect("health json");
    assert_eq!(health["status"], "ok");
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));
    assert!(health["loaded_fonts"].as_u64().unwrap_or(0) > 0);

    // POST /v1/sessions without auth -> 401
    let r = client
        .post(format!("{base}/v1/sessions"))
        .json(&json!({
            "design_id": "J4-1601",
            "customer_session_id": "cust-1",
            "svg": SAMPLE_EDITABLE_SVG
        }))
        .send()
        .await
        .expect("unauth create");
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // POST /v1/sessions with wrong secret -> 401
    let r = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("wrong-secret")
        .json(&json!({
            "design_id": "J4-1601",
            "customer_session_id": "cust-1",
            "svg": SAMPLE_EDITABLE_SVG
        }))
        .send()
        .await
        .expect("bad secret create");
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Valid session creation -> 201
    let created: CreateSessionResponse = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("top-secret-api-key")
        .json(&json!({
            "design_id": "J4-1601",
            "customer_session_id": "cust-1",
            "svg": SAMPLE_EDITABLE_SVG
        }))
        .send()
        .await
        .expect("valid create")
        .json()
        .await
        .expect("create json");

    // WS missing token -> 401
    let ws_missing = client.get(format!("{base}/v1/sessions/{}/ws", created.session_id)).send().await.expect("ws missing");
    assert_eq!(ws_missing.status(), StatusCode::UNAUTHORIZED);

    // WS tampered token -> 401
    let tampered = format!("{}tampered", created.ws_token);
    let ws_tampered = client.get(format!("{base}/v1/sessions/{}/ws?token={tampered}", created.session_id)).send().await.expect("ws tampered");
    assert_eq!(ws_tampered.status(), StatusCode::UNAUTHORIZED);

    // WS expired token -> 401
    let expired_token = mint_session_token(&jwt_secret, &created.session_id, "cust-1", Utc::now() - chrono::Duration::seconds(30)).expect("mint expired");
    let ws_expired = client.get(format!("{base}/v1/sessions/{}/ws?token={expired_token}", created.session_id)).send().await.expect("ws expired");
    assert_eq!(ws_expired.status(), StatusCode::UNAUTHORIZED);

    // WS wrong session token -> 403
    let wrong_session_token =
        mint_session_token(&jwt_secret, "other-session-id", "cust-1", Utc::now() + chrono::Duration::seconds(300)).expect("mint wrong sid");
    let ws_wrong = client.get(format!("{base}/v1/sessions/{}/ws?token={wrong_session_token}", created.session_id)).send().await.expect("ws wrong sid");
    assert_eq!(ws_wrong.status(), StatusCode::FORBIDDEN);

    // Export with wrong session token -> 403
    let exp_wrong = client
        .post(format!("{base}/v1/sessions/{}/export", created.session_id))
        .bearer_auth(&wrong_session_token)
        .json(&json!({ "formats": ["proof_png"] }))
        .send()
        .await
        .expect("export wrong sid");
    assert_eq!(exp_wrong.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn websocket_live_edits_and_full_dtf_tiff_export() {
    let config = Config::for_test("api-secret-live");
    let (addr, _state) = spawn_test_server(config).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");

    // 1. Create session
    let created: CreateSessionResponse = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("api-secret-live")
        .json(&json!({
            "design_id": "J4-1665",
            "editable_id": "ed-1",
            "customer_session_id": "cust-live-1",
            "svg": SAMPLE_EDITABLE_SVG,
            "print_width_in": 2.0,
            "print_height_in": 2.0
        }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");

    // 2. Connect WebSocket with ws_token
    let ws_url = format!("ws://{addr}/v1/sessions/{}/ws?token={}", created.session_id, created.ws_token);
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.expect("ws connect");

    // Initial state + preview frames
    let initial_state = recv_json(&mut ws).await;
    assert_eq!(initial_state["type"], "state");
    assert_eq!(initial_state["revision"], 1);
    assert_eq!(initial_state["can_undo"], false);

    let initial_preview = recv_json(&mut ws).await;
    assert_eq!(initial_preview["type"], "preview");
    assert_eq!(initial_preview["revision"], 1);
    assert_eq!(initial_preview["format"], "png");
    let initial_png = STANDARD.decode(initial_preview["data_base64"].as_str().expect("b64")).expect("decode png");
    assert!(initial_png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));

    // 3. Send rapid live edits (set_text + set_color)
    ws.send(WsMsg::Text(json!({ "op": "set_text", "slot": "sports", "text": "SOCCER" }).to_string().into())).await.expect("send set_text");
    ws.send(WsMsg::Text(json!({ "op": "set_color", "color_id": "color-2", "hex": "#0088ff" }).to_string().into())).await.expect("send set_color");

    // Receive updated state frames and debounced preview PNG frame at revision 3
    let mut updated_png: Option<Vec<u8>> = None;
    for _ in 0..8 {
        let msg = recv_json(&mut ws).await;
        if msg["type"] == "preview" && msg["revision"] == 3 {
            let png = STANDARD.decode(msg["data_base64"].as_str().expect("b64")).expect("decode updated png");
            assert!(png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
            updated_png = Some(png);
            break;
        }
    }
    let updated_png = updated_png.expect("received updated preview frame at revision 3");
    assert_ne!(initial_png, updated_png, "live edit changed rendered pixels");

    let _ = ws.close(None).await;

    // 4. Full print export using session JWT: png_300dpi + dtf_tiff + proof_png + svg_print
    let export_http = client
        .post(format!("{base}/v1/sessions/{}/export", created.session_id))
        .bearer_auth(&created.ws_token)
        .json(&json!({
            "formats": ["png_300dpi", "dtf_tiff", "proof_png", "svg_print"],
            "print_width_in": 2.0,
            "print_height_in": 2.0,
            "dtf_contract_px": 1.0
        }))
        .send()
        .await
        .expect("export");
    let export_status = export_http.status();
    let export_text = export_http.text().await.expect("export text");
    assert_eq!(export_status, StatusCode::OK, "export failed: {export_text}");
    let export_resp: ExportResponse = serde_json::from_str(&export_text).expect("export json");

    assert_eq!(export_resp.revision, 3);
    assert_eq!(export_resp.artifacts.len(), 4);

    // Verify 300 DPI PNG (2.0 in * 300 DPI = 600x600 px, transparent RGBA)
    let png_art = &export_resp.artifacts["png_300dpi"];
    assert_eq!(png_art.width, Some(600));
    assert_eq!(png_art.height, Some(600));
    let png_bytes = STANDARD.decode(png_art.data_base64.as_deref().expect("png b64")).expect("png decode");
    let png_decoder = png::Decoder::new(Cursor::new(&png_bytes));
    let png_reader = png_decoder.read_info().expect("png info");
    assert_eq!(png_reader.info().width, 600);
    assert_eq!(png_reader.info().height, 600);
    assert_eq!(png_reader.info().color_type, png::ColorType::Rgba);

    // Verify DTF TIFF (600x600 px, valid TIFF with contracted white spot channel!)
    let tiff_art = &export_resp.artifacts["dtf_tiff"];
    assert_eq!(tiff_art.width, Some(600));
    assert_eq!(tiff_art.height, Some(600));
    let tiff_bytes = STANDARD.decode(tiff_art.data_base64.as_deref().expect("tiff b64")).expect("tiff decode");

    let mut tiff_dec = tiff::decoder::Decoder::new(Cursor::new(&tiff_bytes)).expect("tiff header");
    let (tw, th) = tiff_dec.dimensions().expect("tiff dims");
    assert_eq!((tw, th), (600, 600));
    let samples_per_pixel = tiff_dec.get_tag_u32(tiff::tags::Tag::SamplesPerPixel).expect("SamplesPerPixel tag");
    assert_eq!(samples_per_pixel, 5, "expected RGBA + DTF white spot channel (5 samples/px)");
    let compression = tiff_dec.get_tag_u32(tiff::tags::Tag::Compression).expect("Compression tag");
    assert_eq!(compression, 5, "expected lossless LZW compression (tag value 5)");
    let photoshop_tag = tiff_dec.get_tag_u8_vec(tiff::tags::Tag::Unknown(34377)).expect("Photoshop IRB tag 34377 present");
    assert!(!photoshop_tag.is_empty(), "expected non-empty Photoshop spot metadata tag 34377");
    let extra_samples = tiff_dec.get_tag_u32_vec(tiff::tags::Tag::ExtraSamples).expect("ExtraSamples tag present in DTF TIFF");
    assert!(extra_samples.len() >= 2, "expected transparency + DTF white spot channel in ExtraSamples, got {extra_samples:?}");
    let uncompressed_bytes = 600 * 600 * 5;
    assert!(
        tiff_bytes.len() < uncompressed_bytes / 4,
        "expected LZW-compressed DTF TIFF ({} bytes) to be <25% of uncompressed ({} bytes)",
        tiff_bytes.len(),
        uncompressed_bytes
    );

    // Round-trip through photocraft_io::import to confirm PhotoCraft reads the spot channel back!
    let reimported = photocraft_io::import("print-dtf.tiff", &tiff_bytes).expect("reimport tiff");
    assert_eq!(reimported.document.size.width, 600);
    assert_eq!(reimported.document.size.height, 600);
    assert!(reimported.document.channels.iter().any(|ch| ch.spot.is_some()), "expected at least one spot channel in exported DTF TIFF");

    // Verify edited SVG export
    let svg_art = &export_resp.artifacts["svg_print"];
    let svg_bytes = STANDARD.decode(svg_art.data_base64.as_deref().expect("svg b64")).expect("svg decode");
    let svg_str = String::from_utf8(svg_bytes).expect("utf8 svg");
    assert!(svg_str.contains(">SOCCER<"));
    assert!(svg_str.contains("#0088ff"));
}

#[tokio::test]
async fn export_uploads_to_signed_put_urls_and_enforces_max_sessions() {
    // Local mock signed-PUT receiver
    type UploadStore = Arc<StdMutex<HashMap<String, Vec<u8>>>>;
    let uploaded: UploadStore = Arc::new(StdMutex::new(HashMap::new()));
    let upload_app = Router::new()
        .route(
            "/upload/{name}",
            put(|AxumState(store): AxumState<UploadStore>, axum::extract::Path(name): axum::extract::Path<String>, body: Bytes| async move {
                store.lock().expect("lock").insert(name, body.to_vec());
                StatusCode::OK
            }),
        )
        .with_state(Arc::clone(&uploaded));

    let upload_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind upload");
    let upload_addr = upload_listener.local_addr().expect("upload addr");
    tokio::spawn(async move {
        axum::serve(upload_listener, upload_app).await.expect("serve upload");
    });

    // Server with max_sessions = 1
    let mut config = Config::for_test("cap-secret");
    config.max_sessions = 1;
    let (addr, _state) = spawn_test_server(config).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");

    let created: CreateSessionResponse = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("cap-secret")
        .json(&json!({
            "design_id": "J4-1601",
            "customer_session_id": "cust-a",
            "svg": SAMPLE_EDITABLE_SVG
        }))
        .send()
        .await
        .expect("create 1")
        .json()
        .await
        .expect("json 1");

    // Second session hits capacity -> 503
    let second = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("cap-secret")
        .json(&json!({
            "design_id": "J4-1602",
            "customer_session_id": "cust-b",
            "svg": SAMPLE_EDITABLE_SVG
        }))
        .send()
        .await
        .expect("create 2");
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Export using signed upload PUT URL
    let exp: ExportResponse = client
        .post(format!("{base}/v1/sessions/{}/export", created.session_id))
        .bearer_auth("cap-secret")
        .json(&json!({
            "formats": ["proof_png"],
            "upload_targets": {
                "proof_png_url": format!("http://{upload_addr}/upload/proof.png")
            }
        }))
        .send()
        .await
        .expect("export upload")
        .json()
        .await
        .expect("export json");

    let proof = &exp.artifacts["proof_png"];
    assert!(proof.uploaded);
    assert!(proof.data_base64.is_none());
    let stored = uploaded.lock().expect("lock");
    let put_bytes = stored.get("proof.png").expect("proof.png uploaded");
    assert_eq!(put_bytes.len(), proof.bytes);
    assert!(put_bytes.starts_with(&[0x89, b'P', b'N', b'G']));
}

async fn recv_json(ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>) -> Value {
    let msg = tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("ws timeout").expect("ws stream open").expect("ws ok");
    match msg {
        WsMsg::Text(t) => serde_json::from_str(&t).expect("valid json frame"),
        other => panic!("expected text JSON frame, got {other:?}"),
    }
}

#[tokio::test]
async fn artwork_visibility_reaches_websocket_preview_and_print_exports() {
    let (addr, _state) = spawn_test_server(Config::for_test("api-secret-artwork")).await;
    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    let created: CreateSessionResponse = client
        .post(format!("{base}/v1/sessions"))
        .bearer_auth("api-secret-artwork")
        .json(&json!({
            "design_id": "J4-1665",
            "customer_session_id": "cust-artwork",
            "svg": SAMPLE_EDITABLE_SVG,
            "print_width_in": 1.0,
            "print_height_in": 1.0
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.artwork_layers.len(), 2);
    let target = "artwork:color:#ffae60";
    assert!(created.artwork_layers.iter().any(|l| l.id == target));

    let ws_url = format!("ws://{addr}/v1/sessions/{}/ws?token={}", created.session_id, created.ws_token);
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let _initial_state = recv_json(&mut ws).await;
    let initial_preview = recv_json(&mut ws).await;

    let steps = [
        (json!({"op":"set_visibility","target":target,"visible":false}), true),
        (json!({"op":"undo"}), false),
        (json!({"op":"redo"}), true),
        (json!({"op":"reset"}), false),
        (json!({"op":"set_visibility","target":target,"visible":false}), true),
    ];
    for (step, hidden) in steps {
        ws.send(WsMsg::Text(step.to_string().into())).await.unwrap();
        let state = loop {
            let frame = recv_json(&mut ws).await;
            if frame["type"] == "state" {
                break frame;
            }
        };
        let preview = loop {
            let frame = recv_json(&mut ws).await;
            if frame["type"] == "preview" && frame["revision"] == state["revision"] {
                break frame;
            }
        };
        assert_eq!(preview["data_base64"] == initial_preview["data_base64"], !hidden);

        let exported: ExportResponse = client
            .post(format!("{base}/v1/sessions/{}/export", created.session_id))
            .bearer_auth(&created.ws_token)
            .json(&json!({"formats":["svg_print","png_300dpi"],"print_width_in":1.0,"print_height_in":1.0}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let svg = STANDARD.decode(exported.artifacts["svg_print"].data_base64.as_deref().unwrap()).unwrap();
        let svg = String::from_utf8(svg).unwrap();
        assert_eq!(svg.contains("display=\"none\""), hidden);
        assert!(svg.contains(">SPORTS</tspan>"));
        let png = STANDARD.decode(exported.artifacts["png_300dpi"].data_base64.as_deref().unwrap()).unwrap();
        let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        let channels = info.color_type.samples();
        let has_orange =
            data[..info.buffer_size()].chunks_exact(channels).any(|p| p[0] > 240 && p[1] > 140 && p[1] < 200 && p[2] < 130 && (channels < 4 || p[3] > 200));
        assert_eq!(has_orange, !hidden);
    }
    let _ = ws.close(None).await;
}
