//! Verify a manual sign-in before the dispatcher assigns account ownership.

use crate::account_runtime::AccountKey;
use mm_client::{Client, Error, Result};
use std::sync::Arc;

pub(super) struct SignInAttempt {
    pub(super) server: String,
    pub(super) login: String,
    pub(super) secret: String,
}

impl SignInAttempt {
    pub(super) async fn password(self) -> (Result<Client>, Option<Self>) {
        let result = Client::login(&self.server, &self.login, &self.secret).await;
        let challenge = !self.login.is_empty() && matches!(result, Err(Error::MfaRequired(_)));
        (result, challenge.then_some(self))
    }

    pub(super) async fn verify(&self, code: &str) -> Result<Client> {
        Client::login_with_mfa(&self.server, &self.login, &self.secret, code).await
    }
}

pub(super) fn can_retry_mfa(error: Error) -> bool {
    matches!(
        error,
        Error::MfaCodeRejected(_) | Error::InvalidInput(_) | Error::Transport
    ) || matches!(super::status(error), Some(408 | 429 | 500..=599))
}

/// Identifies one form submission across password and MFA requests.
#[derive(Clone)]
pub(crate) struct AttemptId(Arc<()>);

impl AttemptId {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub(crate) struct Request {
    id: AttemptId,
    credentials: SignInAttempt,
    code: Option<String>,
}

impl Request {
    #[cfg(test)]
    pub(crate) fn at_fixture_installation(mut self, server: String) -> Self {
        self.credentials.server = server;
        self
    }

    pub(crate) async fn execute(self) -> Completion {
        let (result, challenge) = if let Some(code) = self.code {
            let result = self.credentials.verify(&code).await;
            let retry = result.as_ref().is_err_and(|error| can_retry_mfa(*error));
            (result, retry.then_some(self.credentials))
        } else {
            self.credentials.password().await
        };
        Completion {
            id: self.id,
            result,
            challenge,
        }
    }
}

pub(crate) struct Completion {
    id: AttemptId,
    result: Result<Client>,
    challenge: Option<SignInAttempt>,
}

pub(crate) enum Outcome {
    Challenge(Option<Error>),
    Verified,
    Failed(Error),
}

enum State {
    Pending,
    Challenge(SignInAttempt),
    Verified(Client),
}

struct Current {
    id: AttemptId,
    expected: Option<AccountKey>,
    state: State,
}

/// One owner tracks the attempt. Cancel or begin a different account before
/// routing its commands. The caller may also abort the network task on cancel.
#[derive(Default)]
pub(crate) struct ManualAuth {
    current: Option<Current>,
}

impl ManualAuth {
    pub(crate) fn begin(
        &mut self,
        expected: Option<AccountKey>,
        server: String,
        login: String,
        secret: String,
    ) -> (AttemptId, Request) {
        let id = AttemptId(Arc::new(()));
        self.current = Some(Current {
            id: id.clone(),
            expected,
            state: State::Pending,
        });
        let request = Request {
            id: id.clone(),
            credentials: SignInAttempt {
                server,
                login,
                secret,
            },
            code: None,
        };
        (id, request)
    }

    pub(crate) fn verify(&mut self, id: &AttemptId, code: String) -> Option<Request> {
        let current = self
            .current
            .as_mut()
            .filter(|current| current.id.matches(id))?;
        if !matches!(current.state, State::Challenge(_)) {
            return None;
        }
        let State::Challenge(credentials) = std::mem::replace(&mut current.state, State::Pending)
        else {
            unreachable!("checked the challenge before taking its credentials");
        };
        Some(Request {
            id: id.clone(),
            credentials,
            code: Some(code),
        })
    }

    pub(crate) fn cancel(&mut self, id: &AttemptId) -> bool {
        if self
            .current
            .as_ref()
            .is_some_and(|current| current.id.matches(id))
        {
            self.current = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn complete(&mut self, completion: Completion) -> Option<(AttemptId, Outcome)> {
        let Completion {
            id,
            result,
            challenge,
        } = completion;
        let current = self
            .current
            .as_mut()
            .filter(|current| current.id.matches(&id) && matches!(current.state, State::Pending))?;
        let outcome = match result {
            Ok(client)
                if current.expected.as_ref().is_none_or(|expected| {
                    *expected == AccountKey::new(client.server(), client.me().id.as_str())
                }) =>
            {
                current.state = State::Verified(client);
                Outcome::Verified
            }
            Ok(_) => {
                self.current = None;
                Outcome::Failed(Error::InvalidInput(
                    "This sign-in belongs to a different account.",
                ))
            }
            Err(error) => match challenge {
                Some(credentials) => {
                    current.state = State::Challenge(credentials);
                    Outcome::Challenge((!matches!(error, Error::MfaRequired(_))).then_some(error))
                }
                None => {
                    self.current = None;
                    Outcome::Failed(error)
                }
            },
        };
        Some((id, outcome))
    }

    /// Only call after the dispatcher has accepted this attempt. This still
    /// performs no catalog update and starts no writer.
    pub(crate) fn take_verified(&mut self, id: &AttemptId) -> Option<Client> {
        self.current.as_ref().filter(|current| {
            current.id.matches(id) && matches!(current.state, State::Verified(_))
        })?;
        match self.current.take()?.state {
            State::Verified(client) => Some(client),
            _ => unreachable!("checked that this attempt was verified"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::send_tests::request_with_headers;
    use serde_json::{Value, json};
    use std::time::Duration;
    use tokio::{
        io::AsyncWriteExt,
        net::{TcpListener, TcpStream},
        time::timeout,
    };

    const WAIT: Duration = Duration::from_secs(5);

    async fn fixture() -> (TcpListener, String) {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/", server.local_addr().unwrap());
        (server, address)
    }

    async fn receive(server: &TcpListener, login: &str, code: Option<&str>) -> TcpStream {
        let (mut socket, _) = server.accept().await.unwrap();
        let (headers, body) = request_with_headers(&mut socket).await;
        assert!(headers.starts_with("POST /api/v4/users/login "));
        let mut expected = json!({"login_id": login, "password": "synthetic-password"});
        if let Some(code) = code {
            expected["token"] = json!(code);
        }
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
        socket
    }

    async fn reply(mut socket: TcpStream, user: Option<&str>) {
        let (status, token, body) = match user {
            Some(user) => (
                "200 OK",
                "Token: synthetic-session\r\n",
                json!({"id": user, "username": "same-name"}),
            ),
            None => (
                "401 Unauthorized",
                "",
                json!({"id": "mfa.validate_token.authenticate.app_error"}),
            ),
        };
        let body = body.to_string();
        socket.write_all(format!(
            "HTTP/1.1 {status}\r\n{token}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len(),
        ).as_bytes()).await.unwrap();
    }

    fn begin(auth: &mut ManualAuth, address: &str, user: &str) -> (AttemptId, Request) {
        auth.begin(
            Some(AccountKey::new(address, user)),
            address.into(),
            user.into(),
            "synthetic-password".into(),
        )
    }

    async fn exchange(
        request: Request,
        server: &TcpListener,
        login: &str,
        code: Option<&str>,
        user: Option<&str>,
    ) -> Completion {
        let (completion, ()) = tokio::join!(request.execute(), async {
            reply(receive(server, login, code).await, user).await;
        });
        completion
    }

    #[tokio::test]
    async fn mfa_retry_yields_one_verified_client_for_the_current_attempt() {
        timeout(WAIT, async {
            let (server, address) = fixture().await;
            let mut auth = ManualAuth::default();
            let (id, password) = begin(&mut auth, &address, "a");
            let challenge = exchange(password, &server, "a", None, None).await;
            assert!(matches!(
                auth.complete(challenge),
                Some((_, Outcome::Challenge(None)))
            ));
            let wrong_code = auth.verify(&id, "111111".into()).unwrap();
            assert!(auth.verify(&id, "222222".into()).is_none());
            let rejected = exchange(wrong_code, &server, "a", Some("111111"), None).await;
            assert!(matches!(
                auth.complete(rejected),
                Some((_, Outcome::Challenge(Some(Error::MfaCodeRejected(_)))))
            ));
            let retry = auth.verify(&id, "012345".into()).unwrap();
            let verified = exchange(retry, &server, "a", Some("012345"), Some("a")).await;
            assert!(matches!(
                auth.complete(verified),
                Some((_, Outcome::Verified))
            ));
            assert_eq!(auth.take_verified(&id).unwrap().me().id, "a");
            assert!(auth.take_verified(&id).is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejected_identity_and_late_success_cannot_replace_the_new_attempt() {
        timeout(WAIT, async {
            let (server, address) = fixture().await;
            let mut auth = ManualAuth::default();
            let (a, password) = begin(&mut auth, &address, "a");
            let challenge = exchange(password, &server, "a", None, None).await;
            assert!(matches!(
                auth.complete(challenge),
                Some((_, Outcome::Challenge(None)))
            ));
            let old = tokio::spawn(auth.verify(&a, "012345".into()).unwrap().execute());
            let held_a = receive(&server, "a", Some("012345")).await;
            assert!(auth.cancel(&a));
            let (b, password) = begin(&mut auth, &address, "b");
            assert!(!auth.cancel(&a));
            assert!(auth.verify(&a, "012345".into()).is_none());
            reply(held_a, Some("a")).await;
            assert!(auth.complete(old.await.unwrap()).is_none());

            let wrong_user = exchange(password, &server, "b", None, Some("a")).await;
            assert!(matches!(
                auth.complete(wrong_user),
                Some((_, Outcome::Failed(Error::InvalidInput(_))))
            ));
            assert!(auth.take_verified(&b).is_none());
            let (b, password) = begin(&mut auth, &address, "b");
            let verified = exchange(password, &server, "b", None, Some("b")).await;
            assert!(matches!(
                auth.complete(verified),
                Some((_, Outcome::Verified))
            ));
            assert!(auth.cancel(&b));
            assert!(auth.take_verified(&b).is_none());
        })
        .await
        .unwrap();
    }
}
