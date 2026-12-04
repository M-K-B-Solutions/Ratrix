//! `lk-jwt-service` HTTP OpenID-to-LiveKit JWT exchanger (`POST /sfu/get`).

use std::time::Duration;

use crate::{
    error::RtcError,
    signalling::{
        extract_safe_matrix_errcode, is_valid_livekit_service_url, is_valid_livekit_sfu_url,
        should_fallback_to_legacy_sfu_payload, validate_sfu_token_request, Msc4195SfuTokenRequest,
        SfuTokenRequest, SfuTokenResponse,
    },
    tls::ensure_rustls_crypto_provider,
    traits::SfuJwtExchanger,
};

/// Production [`SfuJwtExchanger`] communicating with `lk-jwt-service` over `reqwest` + `rustls`.
#[derive(Debug, Clone)]
pub struct ReqwestJwtExchanger {
    http: reqwest::Client,
}

impl ReqwestJwtExchanger {
    pub fn new() -> Result<Self, RtcError> {
        ensure_rustls_crypto_provider();
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| RtcError::JwtExchange(format!("failed building HTTP client: {e}")))?;
        Ok(Self { http })
    }

    async fn post_sfu_get<T: serde::Serialize>(
        &self,
        endpoint: &str,
        body: &T,
    ) -> Result<reqwest::Response, RtcError> {
        self.http
            .post(endpoint)
            .json(body)
            .send()
            .await
            .map_err(|e| RtcError::JwtExchange(format!("POST {endpoint} failed: {e}")))
    }
}

impl SfuJwtExchanger for ReqwestJwtExchanger {
    async fn exchange_openid_for_jwt(
        &self,
        service_url: &str,
        request: &SfuTokenRequest,
    ) -> Result<SfuTokenResponse, RtcError> {
        ensure_rustls_crypto_provider();
        if !is_valid_livekit_service_url(service_url) {
            return Err(RtcError::JwtExchange(
                "rejected invalid or insecure LiveKit service_url".to_owned(),
            ));
        }
        validate_sfu_token_request(request)?;
        let base = service_url.trim().trim_end_matches('/');
        let endpoint = format!("{base}/sfu/get");

        let modern_request = Msc4195SfuTokenRequest::from(request);
        let openid_token_present = !modern_request.openid_token.access_token.trim().is_empty();
        tracing::debug!(
            url = %endpoint,
            room_id = %modern_request.room_id,
            slot_id = %modern_request.slot_id,
            claimed_device_id = %modern_request.member.claimed_device_id,
            openid_token.matrix_server_name = %modern_request.openid_token.matrix_server_name,
            openid_token.token_type = %modern_request.openid_token.token_type,
            openid_token.expires_in = modern_request.openid_token.expires_in,
            openid_token_present,
            "Sending POST /sfu/get request to lk-jwt-service"
        );
        let resp = self.post_sfu_get(&endpoint, &modern_request).await?;
        let status = resp.status();
        if status.is_success() {
            let parsed = resp
                .json::<SfuTokenResponse>()
                .await
                .map_err(|e| RtcError::JwtExchange(format!("invalid lk-jwt-service JSON: {e}")))?;
            if !is_valid_livekit_sfu_url(&parsed.url) {
                return Err(RtcError::JwtExchange(
                    "lk-jwt-service returned invalid or insecure SFU URL".to_owned(),
                ));
            }
            return Ok(parsed);
        }

        let body = resp.text().await.unwrap_or_default();
        let errcode = extract_safe_matrix_errcode(&body);
        if should_fallback_to_legacy_sfu_payload(status.as_u16(), &body) {
            tracing::debug!(
                url = %endpoint,
                status = %status,
                errcode = ?errcode,
                body_len = body.len(),
                room = %request.room,
                device_id = %request.device_id,
                openid_token.matrix_server_name = %request.openid_token.matrix_server_name,
                openid_token.token_type = %request.openid_token.token_type,
                openid_token.expires_in = request.openid_token.expires_in,
                openid_token_present,
                "Primary MSC4195 POST /sfu/get rejected; retrying with legacy lk-jwt-service payload"
            );
            let legacy_resp = self.post_sfu_get(&endpoint, request).await?;
            let legacy_status = legacy_resp.status();
            if legacy_status.is_success() {
                let parsed = legacy_resp.json::<SfuTokenResponse>().await.map_err(|e| {
                    RtcError::JwtExchange(format!("invalid lk-jwt-service JSON: {e}"))
                })?;
                if !is_valid_livekit_sfu_url(&parsed.url) {
                    return Err(RtcError::JwtExchange(
                        "lk-jwt-service returned invalid or insecure SFU URL".to_owned(),
                    ));
                }
                return Ok(parsed);
            }
            let legacy_body = legacy_resp.text().await.unwrap_or_default();
            let legacy_errcode = extract_safe_matrix_errcode(&legacy_body);
            let detail = legacy_errcode
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            return Err(RtcError::JwtExchange(format!(
                "POST {endpoint} returned HTTP {legacy_status}{detail}"
            )));
        }

        let detail = errcode.map(|c| format!(" ({c})")).unwrap_or_default();
        Err(RtcError::JwtExchange(format!(
            "POST {endpoint} returned HTTP {status}{detail}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;
    use crate::signalling::{OpenIdTokenPayload, SfuMemberClaim};

    async fn spawn_mock_sfu_server(
        require_legacy_room_field: bool,
    ) -> (String, tokio::task::JoinHandle<Vec<serde_json::Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock sfu");
        let port = listener.local_addr().expect("local addr").port();
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            let max_requests = if require_legacy_room_field { 2 } else { 1 };
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("");
                let json: serde_json::Value =
                    serde_json::from_str(body_str).unwrap_or(serde_json::Value::Null);
                captured.push(json.clone());

                let (status_line, resp_body) = if require_legacy_room_field {
                    if json.get("room").and_then(|v| v.as_str()).is_some()
                        && json.get("device_id").and_then(|v| v.as_str()).is_some()
                    {
                        (
                            "HTTP/1.1 200 OK",
                            r#"{"url":"ws://localhost:7880","jwt":"hdr.eyJzdWIiOiJAYWxpY2U6bG9jYWxob3N0OkRFViJ9.sig"}"#,
                        )
                    } else {
                        (
                            "HTTP/1.1 400 Bad Request",
                            r#"{"errcode":"M_BAD_JSON","error":"missing room"}"#,
                        )
                    }
                } else if json.get("room_id").and_then(|v| v.as_str()).is_some()
                    && json.get("slot_id").and_then(|v| v.as_str()).is_some()
                    && json.get("openid_token").is_some()
                    && json.get("member").is_some()
                    && json.get("device_id").is_none()
                    && json.get("member_id").is_none()
                {
                    (
                        "HTTP/1.1 200 OK",
                        r#"{"url":"wss://livekit.call.matrix.org","jwt":"hdr.eyJzdWIiOiJAYWxpY2U6bWF0cml4Lm9yZzpERVYifQ.sig"}"#,
                    )
                } else {
                    (
                        "HTTP/1.1 400 Bad Request",
                        r#"{"errcode":"M_BAD_JSON","error":"missing required fields"}"#,
                    )
                };

                let resp = format!(
                    "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
            captured
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    fn sample_req() -> SfuTokenRequest {
        SfuTokenRequest {
            room: "!room:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            openid_token: OpenIdTokenPayload {
                access_token: "secret_openid_tok".to_owned(),
                token_type: "Bearer".to_owned(),
                matrix_server_name: "matrix.org".to_owned(),
                expires_in: 3600,
            },
            member: SfuMemberClaim {
                id: "@alice:matrix.org:DEV1".to_owned(),
                claimed_user_id: "@alice:matrix.org".to_owned(),
                claimed_device_id: "DEV1".to_owned(),
            },
        }
    }

    #[tokio::test]
    async fn sfu_get_succeeds_first_try_for_msc4195_and_falls_back_cleanly_for_legacy() {
        let exchanger = ReqwestJwtExchanger::new().expect("exchanger");
        let req = sample_req();

        let (modern_url, modern_srv) = spawn_mock_sfu_server(false).await;
        let modern_resp = exchanger
            .exchange_openid_for_jwt(&modern_url, &req)
            .await
            .expect("msc4195 sfu/get ok");
        assert_eq!(modern_resp.url, "wss://livekit.call.matrix.org");
        let modern_bodies = modern_srv.await.expect("join modern");
        assert_eq!(modern_bodies.len(), 1);
        let mut modern_keys: Vec<&str> = modern_bodies[0]
            .as_object()
            .expect("modern body is JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        modern_keys.sort_unstable();
        assert_eq!(
            modern_keys,
            vec!["member", "openid_token", "room_id", "slot_id"]
        );
        assert_eq!(modern_bodies[0]["room_id"], "!room:matrix.org");
        assert_eq!(modern_bodies[0]["slot_id"], "m.call#ROOM");
        assert!(modern_bodies[0].get("device_id").is_none());
        assert!(modern_bodies[0].get("member_id").is_none());
        assert_eq!(modern_bodies[0]["openid_token"]["token_type"], "Bearer");
        assert_eq!(
            modern_bodies[0]["openid_token"]["matrix_server_name"],
            "matrix.org"
        );
        assert_eq!(modern_bodies[0]["openid_token"]["expires_in"], 3600);
        assert_eq!(modern_bodies[0]["member"]["id"], "@alice:matrix.org:DEV1");
        assert_eq!(
            modern_bodies[0]["member"]["claimed_user_id"],
            "@alice:matrix.org"
        );
        assert_eq!(modern_bodies[0]["member"]["claimed_device_id"], "DEV1");

        let (legacy_url, legacy_srv) = spawn_mock_sfu_server(true).await;
        let legacy_resp = exchanger
            .exchange_openid_for_jwt(&legacy_url, &req)
            .await
            .expect("legacy sfu/get fallback ok");
        assert_eq!(legacy_resp.url, "ws://localhost:7880");
        let legacy_bodies = legacy_srv.await.expect("join legacy");
        assert_eq!(legacy_bodies.len(), 2);
        assert_eq!(legacy_bodies[1]["room"], "!room:matrix.org");
        assert_eq!(legacy_bodies[1]["device_id"], "DEV1");
    }

    #[tokio::test]
    async fn sfu_get_redacts_reflected_openid_tokens_and_rejects_plaintext_non_loopback_urls() {
        let exchanger = ReqwestJwtExchanger::new().expect("exchanger");
        let req = sample_req();

        // Plaintext non-loopback focus service_url rejected before any HTTP call.
        let err_plain = exchanger
            .exchange_openid_for_jwt("http://evil.example:8080", &req)
            .await
            .expect_err("non-loopback http focus must be rejected");
        assert!(err_plain.to_string().contains("invalid or insecure"));

        // Upstream 500 reflecting the posted OpenID token must NEVER surface the token in RtcError.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = r#"{"errcode":"M_UNKNOWN","error":"reflected secret_openid_tok"}"#;
                let resp = format!(
                    "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let err_500 = exchanger
            .exchange_openid_for_jwt(&format!("http://127.0.0.1:{port}"), &req)
            .await
            .expect_err("500 must error");
        let msg = err_500.to_string();
        assert!(!msg.contains("secret_openid_tok"));
        assert!(msg.contains("M_UNKNOWN"));

        // Upstream 200 returning non-loopback plaintext ws:// SFU URL must be rejected.
        let listener2 = TcpListener::bind("127.0.0.1:0").await.expect("bind 2");
        let port2 = listener2.local_addr().expect("addr 2").port();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener2.accept().await {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let body = r#"{"url":"ws://evil-sfu.example:7880","jwt":"hdr.eyJzdWIiOiJAYWxpY2U6bWF0cml4Lm9yZzpERVYifQ.sig"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let err_sfu = exchanger
            .exchange_openid_for_jwt(&format!("http://127.0.0.1:{port2}"), &req)
            .await
            .expect_err("plaintext non-loopback ws:// SFU URL must be rejected");
        assert!(err_sfu.to_string().contains("invalid or insecure SFU URL"));
    }
}
