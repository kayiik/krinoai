//! Pure GitHub HTTP: App JWT signing, installation-token minting,
//! OAuth refresh, light API reads and webhook HMAC verification.
//! No store access here — callers pass the secrets in and keep the
//! tokens out of the database (the in-memory cache lives in Store).
use crate::util::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[cfg(test)]
pub(crate) mod mock;

pub const GITHUB_API: &str = "https://api.github.com";
pub const GITHUB_OAUTH: &str = "https://github.com/login/oauth/access_token";

#[cfg(test)]
thread_local! {
    /// Test-only endpoint override (per test thread, so parallel tests
    /// never see each other's mock). Production always talks to GitHub.
    pub(crate) static TEST_BASE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Unroutable-by-design base for tests that reach GitHub without a
/// mock: the connection is refused at once, so no test makes a live
/// GitHub call.
#[cfg(test)]
const NO_MOCK_BASE: &str = "http://127.0.0.1:9";

fn api_base() -> String {
    #[cfg(test)]
    return TEST_BASE.with(|b| b.borrow().clone()).unwrap_or_else(|| NO_MOCK_BASE.to_owned());
    #[cfg(not(test))]
    GITHUB_API.to_owned()
}

fn oauth_url() -> String {
    #[cfg(test)]
    return format!("{}/login/oauth/access_token", api_base());
    #[cfg(not(test))]
    GITHUB_OAUTH.to_owned()
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
}

fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Decode one PEM block (PKCS#8 `PRIVATE KEY` or PKCS#1 `RSA PRIVATE
/// KEY`) to DER bytes.
fn pem_to_der(pem: &str) -> Result<Vec<u8>> {
    let mut body = String::new();
    let mut in_block = false;
    for line in pem.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN ") {
            in_block = true;
            continue;
        }
        if line.starts_with("-----END ") {
            break;
        }
        if in_block {
            body.push_str(line);
        }
    }
    if body.is_empty() {
        return Err(bad("Private key is not a PEM block"));
    }
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, body.as_bytes())
        .map_err(|_| bad("Private key PEM is not valid base64"))
}

/// Sign a GitHub App JWT: RS256, `iat = now - 60s`, `exp = now + 9m`,
/// `iss = app_id`. Returns the compact JWT; the caller sends it as a
/// Bearer token to the App endpoints.
pub fn sign_app_jwt(app_id: &str, private_key_pem: &str) -> Result<String> {
    let der = pem_to_der(private_key_pem)?;
    // GitHub App keys are usually PKCS#8; some are PKCS#1.
    let pair = RsaKeyPair::from_pkcs8(&der)
        .or_else(|_| RsaKeyPair::from_der(&der))
        .map_err(|_| bad("Private key is not a valid RSA key (expected PKCS#8 or PKCS#1 PEM)"))?;
    let now = now_ms() / 1000;
    let header = b64(br#"{"alg":"RS256","typ":"JWT"}"#);
    let payload = b64(
        format!(
            "{{\"iat\":{},\"exp\":{},\"iss\":\"{}\"}}",
            now - 60,
            now + 9 * 60,
            app_id
        )
        .as_bytes(),
    );
    let signing_input = format!("{header}.{payload}");
    let mut signature = vec![0u8; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut signature,
    )
    .map_err(|_| internal("Failed to sign GitHub App JWT"))?;
    Ok(format!("{signing_input}.{}", b64(&signature)))
}

/// GitHub's installation-token `expires_at` is at most an hour out;
/// the cache TTL is 55 minutes regardless, so no date parsing is
/// needed — the token is simply treated as expiring then.
fn token_expiry() -> i64 {
    now_ms() + 55 * 60_000
}

/// Mint an installation access token for a GitHub App:
/// POST /app/installations/{id}/access_tokens with the App JWT.
/// Returns (token, expires_at_ms).
pub fn mint_installation_token(
    app_id: &str,
    private_key_pem: &str,
    installation_id: i64,
) -> Result<(String, i64)> {
    let jwt = sign_app_jwt(app_id, private_key_pem)?;
    let mut res = agent()
        .post(format!("{}/app/installations/{installation_id}/access_tokens", api_base()))
        .header("Authorization", format!("Bearer {jwt}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "krino")
        .send_empty()
        .map_err(|e| github_http_error(e, "mint installation token"))?;
    let body = res
        .body_mut()
        .read_json::<Value>()
        .map_err(|_| internal("GitHub returned an unreadable installation-token response"))?;
    let token = body
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| internal("GitHub returned no installation token"))?
        .to_owned();
    Ok((token, token_expiry()))
}

/// Exchange an OAuth refresh token for a fresh access token.
/// Returns (access_token, new_refresh_token, expires_at_ms).
/// `client_secret` is None for public OAuth apps.
pub fn refresh_oauth_token(
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<(String, Option<String>, i64)> {
    let mut body = json!({
        "client_id": client_id,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
    });
    if let Some(secret) = client_secret {
        body["client_secret"] = json!(secret);
    }
    let mut res = agent()
        .post(oauth_url())
        .header("Accept", "application/json")
        .header("User-Agent", "krino")
        .send_json(body)
        .map_err(|e| github_http_error(e, "refresh OAuth token"))?;
    let parsed = res
        .body_mut()
        .read_json::<Value>()
        .map_err(|_| internal("GitHub returned an unreadable OAuth response"))?;
    if let Some(err) = parsed.get("error").and_then(Value::as_str) {
        // invalid_grant means the refresh token is dead: the caller
        // revokes the connection (see Store::github_token).
        return Err(Error::new(
            409,
            if err == "invalid_grant" {
                "CONNECTION_REVOKED"
            } else {
                "CONNECTION_NOT_GRANTED"
            },
            format!("GitHub OAuth refresh failed: {err}"),
        ));
    }
    let token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| internal("GitHub returned no OAuth access token"))?
        .to_owned();
    let new_refresh = parsed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let expires = parsed
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|s| now_ms() + s * 1000)
        .unwrap_or_else(|| now_ms() + 55 * 60_000);
    Ok((token, new_refresh, expires))
}

/// Exchange an OAuth authorization code for tokens. Only the refresh
/// token is kept by the caller; the access token is used once to
/// verify the account via GET /user and then discarded.
pub fn exchange_oauth_code(
    client_id: &str,
    client_secret: Option<&str>,
    code: &str,
    redirect_uri: &str,
) -> Result<Value> {
    let mut body = json!({
        "client_id": client_id,
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": redirect_uri,
    });
    if let Some(secret) = client_secret {
        body["client_secret"] = json!(secret);
    }
    let mut res = agent()
        .post(oauth_url())
        .header("Accept", "application/json")
        .header("User-Agent", "krino")
        .send_json(body)
        .map_err(|e| github_http_error(e, "exchange OAuth code"))?;
    let parsed = res
        .body_mut()
        .read_json::<Value>()
        .map_err(|_| internal("GitHub returned an unreadable OAuth response"))?;
    if let Some(err) = parsed.get("error").and_then(Value::as_str) {
        return Err(Error::new(
            409,
            "CONNECTION_NOT_GRANTED",
            format!("GitHub OAuth exchange failed: {err}"),
        ));
    }
    Ok(parsed)
}

/// Revoke an OAuth app grant: `DELETE /applications/{client_id}/grant`,
/// authenticated with the app's client credentials. GitHub revokes
/// every token issued under the grant, the refresh token included.
pub fn revoke_oauth_grant(client_id: &str, client_secret: &str, access_token: &str) -> Result<()> {
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
    agent()
        .delete(format!("{}/applications/{client_id}/grant", api_base()))
        .header("Authorization", format!("Basic {basic}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "krino")
        .force_send_body()
        .send_json(json!({"access_token": access_token}))
        .map_err(|e| github_http_error(e, "revoke the OAuth grant"))?;
    Ok(())
}

/// Revoke a GitHub App installation token: `DELETE /installation/token`,
/// authenticated with that token.
pub fn revoke_installation_token(token: &str) -> Result<()> {
    agent()
        .delete(format!("{}/installation/token", api_base()))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "krino")
        .call()
        .map_err(|e| github_http_error(e, "revoke the installation token"))?;
    Ok(())
}

/// One authenticated GET against api.github.com. `path` starts with `/`.
pub fn api_get(token: &str, path: &str) -> Result<Value> {
    api_get_scopes(token, path).map(|(body, _)| body)
}

/// Like `api_get`, also returning the OAuth scopes GitHub reports in
/// `X-OAuth-Scopes`: `None` when the header is absent (GitHub App
/// user-to-server, installation and fine-grained tokens carry no
/// scopes), `Some(list)` for classic OAuth tokens (possibly empty).
pub fn api_get_scopes(token: &str, path: &str) -> Result<(Value, Option<Vec<String>>)> {
    let mut res = agent()
        .get(format!("{}{path}", api_base()))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "krino")
        .call()
        .map_err(|e| github_http_error(e, &format!("GitHub API GET {path}")))?;
    let scopes = res
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<String>>()
        });
    let body = res
        .body_mut()
        .read_json::<Value>()
        .map_err(|_| Error::new(502, "GITHUB_UNAVAILABLE", "GitHub returned an unreadable API response"))?;
    Ok((body, scopes))
}

/// One GraphQL call (`POST /graphql`). Returns the `data` object. A
/// GraphQL error body is mapped to a typed Krino error so a board
/// the token cannot see is "denied"/"not found", never a silent null.
pub fn graphql(token: &str, query: &str, variables: Value) -> Result<Value> {
    let mut res = agent()
        .post(format!("{}/graphql", api_base()))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "krino")
        .send_json(json!({"query": query, "variables": variables}))
        .map_err(|e| github_http_error(e, "GitHub GraphQL call"))?;
    let parsed = res
        .body_mut()
        .read_json::<Value>()
        .map_err(|_| Error::new(502, "GITHUB_UNAVAILABLE", "GitHub returned an unreadable GraphQL response"))?;
    if let Some(errors) = parsed.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty()) {
        let kind = errors
            .iter()
            .filter_map(|e| e.get("type").and_then(Value::as_str))
            .next()
            .unwrap_or("");
        let message = errors
            .iter()
            .filter_map(|e| e.get("message").and_then(Value::as_str))
            .next()
            .unwrap_or("GraphQL error");
        let (status, code) = match kind {
            "NOT_FOUND" => (404, "BOARD_NOT_FOUND"),
            "FORBIDDEN" | "INSUFFICIENT_SCOPES" => (403, "BOARD_ACCESS_DENIED"),
            _ => (502, "GITHUB_UNAVAILABLE"),
        };
        return Err(Error::new(status, code, format!("GitHub refused the board request: {message}")));
    }
    parsed
        .get("data")
        .cloned()
        .filter(|d| !d.is_null())
        .ok_or_else(|| Error::new(502, "GITHUB_UNAVAILABLE", "GitHub returned no GraphQL data"))
}

fn github_http_error(e: ureq::Error, what: &str) -> Error {
    match e {
        // A 401 is an auth problem, not an outage: typed so callers
        // never retry it as transient.
        ureq::Error::StatusCode(401) => Error::new(
            502,
            "GITHUB_UNAUTHORIZED",
            format!("GitHub refused to {what} (HTTP 401)"),
        ),
        ureq::Error::StatusCode(status) => Error::new(
            502,
            "GITHUB_UNAVAILABLE",
            format!("GitHub refused to {what} (HTTP {status})"),
        ),
        other => Error::new(
            502,
            "GITHUB_UNAVAILABLE",
            format!("Could not {what}: {other}"),
        ),
    }
}

/// HMAC-SHA256 hex of `body` under `secret` (sha2 only; no hmac crate).
pub fn hmac_sha256_hex(secret: &str, body: &[u8]) -> String {
    let mut key = secret.as_bytes().to_vec();
    if key.len() > 64 {
        key = Sha256::digest(&key).to_vec();
    }
    key.resize(64, 0);
    let mut ipad = vec![0x36u8; 64];
    let mut opad = vec![0x5cu8; 64];
    for (i, b) in key.iter().enumerate() {
        ipad[i] ^= b;
        opad[i] ^= b;
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(body);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(inner_hash);
    outer
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Verify a GitHub webhook signature header (`sha256=<hex>`) against
/// the stored webhook secret. Constant-time-ish compare; a missing or
/// malformed header never verifies.
pub fn verify_webhook_signature(secret: &str, body: &[u8], signature: &str) -> bool {
    let Some(hex) = signature.strip_prefix("sha256=") else {
        return false;
    };
    let expected = hmac_sha256_hex(secret, body);
    crate::app::same_secret(&expected, hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    // A throwaway 2048-bit RSA key generated for this test only; it
    // signs nothing real.
    const TEST_KEY: &str = include_str!("../../tests/fixtures/test_app_key.pem");

    #[test]
    fn app_jwt_has_rs256_header_and_nine_minute_expiry() {
        let jwt = sign_app_jwt("12345", TEST_KEY).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD.decode(parts[0]).unwrap(),
        )
        .unwrap();
        assert_eq!(header["alg"], "RS256");
        let payload: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD.decode(parts[1]).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["iss"], "12345");
        assert_eq!(
            payload["exp"].as_i64().unwrap() - payload["iat"].as_i64().unwrap(),
            600
        );
        assert!(sign_app_jwt("12345", "not a pem").is_err());
        assert!(sign_app_jwt("12345", "-----BEGIN PRIVATE KEY-----\naGVsbG8=\n-----END PRIVATE KEY-----").is_err());
    }

    #[test]
    fn webhook_signature_verifies_and_rejects_tampering() {
        let secret = "whsec-test";
        let body = br#"{"action":"opened"}"#;
        let good = format!("sha256={}", hmac_sha256_hex(secret, body));
        assert!(verify_webhook_signature(secret, body, &good));
        assert!(!verify_webhook_signature(secret, br#"{"action":"closed"}"#, &good));
        assert!(!verify_webhook_signature(secret, body, "sha256=00"));
        assert!(!verify_webhook_signature(secret, body, "sha1=abc"));
        assert!(!verify_webhook_signature("other", body, &good));
    }
}
