//! Provider-neutral OAuth token lookup for the mail protocols.

pub async fn access_token(
    secret: &str,
    account_id: Option<&str>,
) -> Result<Option<String>, String> {
    if secret.starts_with(super::microsoft_oauth::REFRESH_TOKEN_PREFIX) {
        super::microsoft_oauth::access_token(secret, account_id).await
    } else {
        super::google_oauth::access_token(secret).await
    }
}
