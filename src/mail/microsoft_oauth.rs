//! Microsoft OAuth for Outlook and Microsoft 365 accounts using the installed-app flow.

use std::{thread, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::Rng;
use reqwest::Client;
use serde::Deserialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use url::Url;

const AUTHORIZATION_ENDPOINT: &str =
    "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const TOKEN_ENDPOINT: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
/// Set this to the Application (client) ID from the developer-owned Entra app registration.
pub const MICROSOFT_CLIENT_ID: &str = "3b9505c4-fb29-4074-80b9-6f8011261ac5";
pub const REFRESH_TOKEN_PREFIX: &str = "microsoft-oauth2-refresh:";
const SCOPES: &str = "openid profile email offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

pub struct MicrosoftAccount {
    pub email: String,
    pub refresh_token: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

#[derive(Deserialize)]
struct TokenErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

#[derive(Deserialize)]
struct IdTokenClaims {
    email: Option<String>,
    preferred_username: Option<String>,
    nonce: Option<String>,
}

pub fn sign_in_in_background() -> async_channel::Receiver<Result<MicrosoftAccount, String>> {
    let (tx, rx) = async_channel::bounded(1);
    let worker_tx = tx.clone();
    let spawn_result = thread::Builder::new()
        .name("photon-mail-microsoft-oauth".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| format!("Couldn't start Microsoft sign-in: {error}"))
                .and_then(|runtime| runtime.block_on(authorize()));
            let _ = worker_tx.send_blocking(result);
        });
    if let Err(error) = spawn_result {
        let _ = tx.send_blocking(Err(format!("Couldn't start Microsoft sign-in: {error}")));
    }
    rx
}

async fn authorize() -> Result<MicrosoftAccount, String> {
    if MICROSOFT_CLIENT_ID.trim().is_empty() {
        return Err("Microsoft sign-in is not configured. The app developer must set up the Microsoft OAuth client ID.".to_string());
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| format!("Couldn't start the local Microsoft sign-in callback: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    let redirect_uri = format!("http://localhost:{port}");
    let state = random_url_token();
    let nonce = random_url_token();
    let verifier = random_url_token();
    let challenge = pkce_challenge(&verifier);
    let authorization_url = authorization_url(
        MICROSOFT_CLIENT_ID,
        &redirect_uri,
        &state,
        &nonce,
        &challenge,
    )?;

    open::that(authorization_url.as_str())
        .map_err(|error| format!("Couldn't open a browser for Microsoft sign-in: {error}"))?;
    let code = timeout(
        CALLBACK_TIMEOUT,
        wait_for_authorization_code(listener, &state),
    )
    .await
    .map_err(|_| "Microsoft sign-in timed out. Please try again.".to_string())??;

    let http = Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("Couldn't prepare Microsoft sign-in: {error}"))?;
    let token = exchange_code(&http, &code, &verifier, &redirect_uri).await?;
    let refresh_token = token.refresh_token.ok_or_else(|| {
        "Microsoft didn't return a refresh token. Try signing in again and approve offline access."
            .to_string()
    })?;
    let id_token = token
        .id_token
        .ok_or_else(|| "Microsoft didn't return an account identity.".to_string())?;
    let email = email_from_id_token(&id_token, &nonce)?;
    Ok(MicrosoftAccount {
        email,
        refresh_token,
    })
}

fn random_url_token() -> String {
    let mut bytes = [0; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn pkce_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn authorization_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    challenge: &str,
) -> Result<Url, String> {
    let mut url = Url::parse(AUTHORIZATION_ENDPOINT)
        .map_err(|error| format!("Invalid Microsoft authorization endpoint: {error}"))?;
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("response_mode", "query")
        .append_pair("scope", SCOPES)
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256");
    Ok(url)
}

async fn wait_for_authorization_code(
    listener: TcpListener,
    expected_state: &str,
) -> Result<String, String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|error| format!("Microsoft sign-in callback failed: {error}"))?;
        let request = read_callback_request(&mut stream).await?;
        let Some(target) = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
        else {
            write_callback_response(&mut stream, 400, "Invalid sign-in callback.").await;
            continue;
        };
        if !target.starts_with('/') || target.starts_with("//") {
            write_callback_response(&mut stream, 400, "Invalid sign-in callback.").await;
            continue;
        }
        let callback = Url::parse(&format!("http://localhost{target}"))
            .map_err(|error| format!("Invalid Microsoft sign-in callback: {error}"))?;
        if callback.path() != "/" {
            write_callback_response(&mut stream, 404, "Not found.").await;
            continue;
        }

        match callback_result(&callback, expected_state) {
            Ok(code) => {
                write_callback_response(
                    &mut stream,
                    200,
                    "Microsoft sign-in complete. You can close this browser window and return to Photon Mail.",
                )
                .await;
                return Ok(code);
            }
            Err(error) if error == "Invalid OAuth state." => {
                write_callback_response(&mut stream, 400, "Invalid sign-in callback.").await;
            }
            Err(error) => {
                write_callback_response(&mut stream, 400, "Microsoft sign-in was not completed.")
                    .await;
                return Err(error);
            }
        }
    }
}

async fn read_callback_request(stream: &mut TcpStream) -> Result<String, String> {
    let mut request = Vec::with_capacity(1024);
    let mut chunk = [0; 512];
    loop {
        let count = stream
            .read(&mut chunk)
            .await
            .map_err(|error| format!("Couldn't read the Microsoft sign-in callback: {error}"))?;
        if count == 0 {
            return Err("Microsoft closed the sign-in callback without a response.".to_string());
        }
        request.extend_from_slice(&chunk[..count]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if request.len() >= 8192 {
            return Err("Microsoft sign-in callback headers were too large.".to_string());
        }
    }
    Ok(String::from_utf8_lossy(&request).into_owned())
}

fn callback_result(callback: &Url, expected_state: &str) -> Result<String, String> {
    let mut state = None;
    let mut code = None;
    let mut oauth_error = None;
    let mut error_description = None;
    for (key, value) in callback.query_pairs() {
        match key.as_ref() {
            "state" => state = Some(value.into_owned()),
            "code" => code = Some(value.into_owned()),
            "error" => oauth_error = Some(value.into_owned()),
            "error_description" => error_description = Some(value.into_owned()),
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Err("Invalid OAuth state.".to_string());
    }
    if let Some(error) = oauth_error {
        return Err(if error == "access_denied" {
            "Microsoft sign-in was cancelled.".to_string()
        } else {
            format!(
                "Microsoft sign-in failed: {}{}",
                error,
                error_description
                    .map(|description| format!(" ({description})"))
                    .unwrap_or_default()
            )
        });
    }
    code.filter(|value| !value.is_empty())
        .ok_or_else(|| "Microsoft did not return an authorization code.".to_string())
}

async fn write_callback_response(stream: &mut TcpStream, status: u16, text: &str) {
    let status_text = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let body =
        format!("<!doctype html><meta charset=\"utf-8\"><title>Photon Mail</title><p>{text}</p>");
    let response = format!(
        "HTTP/1.1 {status} {status_text}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

async fn exchange_code(
    http: &Client,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, String> {
    let response = http
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", MICROSOFT_CLIENT_ID),
            ("code", code),
            ("code_verifier", verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
            ("scope", SCOPES),
        ])
        .send()
        .await
        .map_err(|error| format!("Couldn't contact Microsoft's sign-in service: {error}"))?;
    parse_token_response(response, "Microsoft authorization-code exchange").await
}

/// Resolve a Microsoft refresh token to an access token, storing rotated refresh tokens.
/// Check the keyring first so the mail and IDLE connections share token rotations.
pub async fn access_token(
    secret: &str,
    account_id: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(mut refresh_token) = secret
        .strip_prefix(REFRESH_TOKEN_PREFIX)
        .map(str::to_string)
    else {
        if let Some(token) = secret.strip_prefix("oauth2:") {
            if token.is_empty() {
                return Err("OAuth2 access token is empty.".to_string());
            }
            return Ok(Some(token.to_string()));
        }
        return Ok(None);
    };
    if MICROSOFT_CLIENT_ID.trim().is_empty() {
        return Err("Microsoft sign-in is not configured. The app developer must set up the Microsoft OAuth client ID.".to_string());
    }
    if refresh_token.is_empty() {
        return Err("Microsoft OAuth2 refresh token is empty.".to_string());
    }

    if let Some(id) = account_id {
        let id = id.to_string();
        if let Ok(Ok(saved)) =
            tokio::task::spawn_blocking(move || crate::mail::config::load_password(&id)).await
        {
            if let Some(saved_token) = saved.strip_prefix(REFRESH_TOKEN_PREFIX) {
                if !saved_token.is_empty() {
                    refresh_token = saved_token.to_string();
                }
            }
        }
    }

    let http = Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("Couldn't prepare Microsoft token refresh: {error}"))?;
    let response = http
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", MICROSOFT_CLIENT_ID),
            ("refresh_token", refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .map_err(|error| format!("Couldn't contact Microsoft's sign-in service: {error}"))?;
    let token = parse_token_response(response, "Microsoft access-token refresh").await?;

    if let (Some(id), Some(rotated_token)) = (account_id, token.refresh_token.as_deref()) {
        if rotated_token != refresh_token {
            let id = id.to_string();
            let secret = format!("{REFRESH_TOKEN_PREFIX}{rotated_token}");
            let stored = tokio::task::spawn_blocking(move || {
                crate::mail::config::save_password(&id, &secret)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            stored.map_err(|error| {
                format!("Microsoft refreshed the sign-in but Photon Mail couldn't save the new token: {error}")
            })?;
        }
    }
    Ok(Some(token.access_token))
}

async fn parse_token_response(
    response: reqwest::Response,
    operation: &str,
) -> Result<TokenResponse, String> {
    let status = response.status();
    let body = response
        .bytes()
        .await
        .map_err(|error| format!("Couldn't read Microsoft's token response: {error}"))?;
    if !status.is_success() {
        let detail = token_error_details(&body)
            .unwrap_or_else(|| "reconnect the Microsoft account if access was revoked".to_string());
        return Err(format!("{operation} failed ({status}): {detail}"));
    }
    let token: TokenResponse = serde_json::from_slice(&body)
        .map_err(|error| format!("Microsoft returned an invalid token response: {error}"))?;
    if token.access_token.is_empty() {
        return Err("Microsoft returned an empty access token.".to_string());
    }
    Ok(token)
}

fn token_error_details(body: &[u8]) -> Option<String> {
    let TokenErrorResponse {
        error,
        error_description,
    } = serde_json::from_slice(body).ok()?;
    match (error, error_description) {
        (Some(error), Some(description)) => Some(format!("{error}: {description}")),
        (Some(error), None) => Some(error),
        (None, Some(description)) => Some(description),
        (None, None) => None,
    }
}

fn email_from_id_token(token: &str, expected_nonce: &str) -> Result<String, String> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| "Microsoft returned an invalid account identity.".to_string())?;
    let payload = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| "Microsoft returned an invalid account identity.".to_string())?;
    let claims: IdTokenClaims = serde_json::from_slice(&payload)
        .map_err(|_| "Microsoft returned an invalid account identity.".to_string())?;
    if claims.nonce.as_deref() != Some(expected_nonce) {
        return Err("Microsoft sign-in returned an invalid account identity.".to_string());
    }
    claims
        .email
        .filter(|value| value.contains('@'))
        .or_else(|| {
            claims
                .preferred_username
                .filter(|value| value.contains('@'))
        })
        .ok_or_else(|| "Microsoft didn't provide an email address for this account.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc_7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn callback_requires_the_matching_state_and_authorization_code() {
        let callback = Url::parse("http://localhost/?state=secure&code=abc").unwrap();
        assert_eq!(callback_result(&callback, "secure").unwrap(), "abc");
        assert_eq!(
            callback_result(&callback, "wrong").unwrap_err(),
            "Invalid OAuth state."
        );
        let denied = Url::parse("http://localhost/?state=secure&error=access_denied").unwrap();
        assert_eq!(
            callback_result(&denied, "secure").unwrap_err(),
            "Microsoft sign-in was cancelled."
        );
    }

    #[test]
    fn authorization_uses_loopback_pkce_and_exchange_scopes() {
        let url = authorization_url(
            "client",
            "http://localhost:4321",
            "state",
            "nonce",
            "challenge",
        )
        .unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(query.get("state").map(String::as_str), Some("state"));
        assert_eq!(query.get("nonce").map(String::as_str), Some("nonce"));
        assert_eq!(
            query.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(
            query
                .get("scope")
                .is_some_and(|scope| scope.contains("IMAP.AccessAsUser.All"))
        );
        assert!(
            query
                .get("scope")
                .is_some_and(|scope| scope.contains("SMTP.Send"))
        );
    }

    #[test]
    fn account_identity_requires_matching_nonce_and_email() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"email":"person@example.com","nonce":"secure"}"#);
        assert_eq!(
            email_from_id_token(&format!("header.{payload}.signature"), "secure").unwrap(),
            "person@example.com"
        );
        assert!(email_from_id_token(&format!("header.{payload}.signature"), "wrong").is_err());
    }
}
