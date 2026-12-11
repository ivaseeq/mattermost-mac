//! Recognize password-login challenges without exposing the server error body.

use reqwest::{Response, StatusCode};
use serde::Deserialize;

use crate::{Error, Result};

const MAX_LOGIN_ERROR_BYTES: usize = 8 * 1024;

#[derive(Deserialize)]
struct LoginError {
    id: VerificationErrorId,
}

#[derive(Deserialize)]
enum VerificationErrorId {
    // Both IDs are deliberately preserved by Mattermost's v12 password-login endpoint.
    #[serde(rename = "mfa.validate_token.authenticate.app_error")]
    Authenticate,
    #[serde(rename = "api.user.check_user_mfa.bad_code.app_error")]
    BadCode,
}

pub(super) fn verification_code(code: &str) -> Result<&str> {
    let code = code.trim();
    if code.len() == 6 && code.bytes().all(|digit| digit.is_ascii_digit()) {
        Ok(code)
    } else {
        Err(Error::InvalidInput("Enter a six-digit verification code."))
    }
}

pub(super) async fn checked(
    result: reqwest::Result<Response>,
    code_was_submitted: bool,
) -> Result<Response> {
    let mut response = result.map_err(|_| Error::Transport)?;
    let status = response.status();
    if !matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED) {
        return crate::checked(Ok(response));
    }

    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_LOGIN_ERROR_BYTES - body.len() => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return Err(Error::Http(status)),
        }
    }

    // The same ID can describe an omitted or a rejected token. The request tells us
    // which prompt to show. Never retain or display the server's message.
    match serde_json::from_slice::<LoginError>(&body).map(|error| error.id) {
        Ok(VerificationErrorId::Authenticate | VerificationErrorId::BadCode) => {
            if code_was_submitted {
                Err(Error::MfaCodeRejected(status))
            } else {
                Err(Error::MfaRequired(status))
            }
        }
        Err(_) => Err(Error::Http(status)),
    }
}
