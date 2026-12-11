//! `ClientOptions`: base URL override, timeouts, and the errors a POST or
//! DELETE returns. Runs against a local TCP server, so no credentials needed.

use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{json, Value};
use tastytrade_rs::api::base::TastyError;
use tastytrade_rs::{ClientOptions, OAuth2Config, OAuth2Token, TastyTrade};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Serve one canned reply per connection, in order; `None` never answers.
/// Returns the base URL and a channel of the requests received.
async fn serve(replies: Vec<Option<(u16, &'static str)>>) -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for reply in replies {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let body_len = text[..head_end]
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if buf.len() >= head_end + 4 + body_len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            tx.send(String::from_utf8_lossy(&buf).to_string()).unwrap();
            match reply {
                Some((status, body)) => {
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
                None => tokio::time::sleep(Duration::from_secs(30)).await,
            }
        }
    });
    (base, rx)
}

fn config() -> OAuth2Config {
    OAuth2Config {
        client_id: "id".into(),
        client_secret: "secret".into(),
        redirect_uri: "http://localhost".into(),
        scopes: vec![],
    }
}

fn token(expires_in: i64) -> OAuth2Token {
    OAuth2Token {
        access_token: "access".into(),
        refresh_token: "refresh".into(),
        token_type: "Bearer".into(),
        expires_in,
        obtained_at: Utc::now(),
        id_token: None,
    }
}

async fn client(base: &str, options: ClientOptions) -> TastyTrade {
    let options = ClientOptions { base_url: Some(base.to_string()), ..options };
    TastyTrade::from_token_with_options(config(), token(3600), false, options).await.unwrap()
}

#[tokio::test]
async fn post_goes_to_the_base_url_and_decodes_success() {
    let (base, mut requests) = serve(vec![Some((201, r#"{"data":{"id":7}}"#))]).await;
    let tasty = client(&base, ClientOptions::default()).await;

    let data: Value = tasty.post("/accounts/A1/orders", json!({"x": 1})).await.unwrap();

    assert_eq!(data, json!({"id": 7}));
    let request = requests.recv().await.unwrap();
    assert!(request.starts_with("POST /accounts/A1/orders "), "{request}");
    assert!(request.ends_with(r#"{"x":1}"#), "{request}");
}

#[tokio::test]
async fn expired_token_refreshes_against_the_base_url() {
    let (base, mut requests) =
        serve(vec![Some((200, r#"{"access_token":"new","token_type":"Bearer","expires_in":900}"#))]).await;
    let options = ClientOptions { base_url: Some(base), ..Default::default() };

    let tasty = TastyTrade::from_token_with_options(config(), token(0), false, options).await.unwrap();

    assert_eq!(tasty.get_token().await.access_token, "new");
    assert!(requests.recv().await.unwrap().starts_with("POST /oauth/token "));
}

#[tokio::test]
async fn api_error_keeps_the_http_status() {
    let (base, _requests) =
        serve(vec![Some((422, r#"{"error":{"code":"margin_check_failed","message":"no buying power"}}"#))]).await;
    let tasty = client(&base, ClientOptions::default()).await;

    let err = tasty.post::<Value, _, _>("/accounts/A1/orders", json!({})).await.unwrap_err();

    match err {
        TastyError::ApiStatus { status, error } => {
            assert_eq!(status, 422);
            assert_eq!(error.message, "no buying power");
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn undecodable_success_body_is_unexpected_response_with_status() {
    let (base, _requests) = serve(vec![Some((201, "<html>ok</html>"))]).await;
    let tasty = client(&base, ClientOptions::default()).await;

    let err = tasty.delete::<Value, _>("/accounts/A1/orders/9").await.unwrap_err();

    assert!(
        matches!(&err, TastyError::UnexpectedResponse { status: 201, body } if body == "<html>ok</html>"),
        "{err:?}"
    );
}

#[tokio::test]
async fn server_error_with_a_success_shaped_body_is_not_success() {
    let (base, _requests) = serve(vec![Some((502, r#"{"data":{"id":7}}"#))]).await;
    let tasty = client(&base, ClientOptions::default()).await;

    let err = tasty.post::<Value, _, _>("/accounts/A1/orders", json!({})).await.unwrap_err();

    assert!(matches!(err, TastyError::UnexpectedResponse { status: 502, .. }), "{err:?}");
}

#[tokio::test]
async fn write_timeout_applies_to_post_only() {
    let (base, _requests) = serve(vec![None]).await;
    let options = ClientOptions { write_timeout: Some(Duration::from_millis(200)), ..Default::default() };
    let tasty = client(&base, options).await;

    let started = Instant::now();
    let err = tasty.post::<Value, _, _>("/accounts/A1/orders", json!({})).await.unwrap_err();

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(&err, TastyError::Reqwest(e) if e.is_timeout() && !e.is_connect()), "{err:?}");
}

#[tokio::test]
async fn request_timeout_applies_to_get() {
    let (base, _requests) = serve(vec![None]).await;
    let options = ClientOptions { request_timeout: Some(Duration::from_millis(200)), ..Default::default() };
    let tasty = client(&base, options).await;

    let err = tasty.get::<Value, _>("/customers/me").await.unwrap_err();

    assert!(matches!(&err, TastyError::Reqwest(e) if e.is_timeout()), "{err:?}");
}

#[tokio::test]
async fn refused_connection_is_a_connect_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let tasty = client(&base, ClientOptions::default()).await;

    let err = tasty.post::<Value, _, _>("/accounts/A1/orders", json!({})).await.unwrap_err();

    assert!(matches!(&err, TastyError::Reqwest(e) if e.is_connect()), "{err:?}");
}
