//! Spotify Social Connect for the account that owns the active Soloist player.
//! Session identifiers and invitations never enter logs or persistent state.

use std::time::Duration;

use reqwest::{Client, Response, StatusCode, Url};
use serde_json::Value;

const SESSIONS: &str = "https://spclient.wg.spotify.com/social-connect/v2/sessions";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Read,
    Start,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Access,
    Forbidden,
    Device,
    Unavailable,
    Unconfirmed,
    RateLimited(Duration),
}

// Deliberately no Debug or Serialize: the invitation grants access to the Jam.
pub struct Session {
    id: String,
    pub owner: Option<bool>,
    pub participants: Option<usize>,
    pub invitation: Option<String>,
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn invitation(session: &Value) -> Option<String> {
    if let Some(id) = session["join_session_uri"]
        .as_str()
        .and_then(|value| value.strip_prefix("spotify:socialsession:"))
        .filter(|id| token(id))
    {
        return Some(format!("https://open.spotify.com/socialsession/{id}"));
    }
    let url = Url::parse(session["join_session_url"].as_str()?).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let path = url.path();
    match url.host_str()? {
        "open.spotify.com" if path.strip_prefix("/socialsession/").is_some_and(token) => (),
        "spotify.link" if path.strip_prefix('/').is_some_and(token) => (),
        _ => return None,
    }
    Some(url.into())
}

fn parse(body: &Value, device: &str) -> Result<Session, Failure> {
    let session = body
        .get("session")
        .or_else(|| body.get("social_session"))
        .unwrap_or(body);
    let id = session["session_id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or(Failure::Unavailable)?;
    let owner = session["is_session_owner"].as_bool();
    if owner == Some(true)
        && session["host_active_device_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && id != device)
    {
        return Err(Failure::Device);
    }
    Ok(Session {
        id: id.to_owned(),
        owner,
        participants: session["session_members"].as_array().map(Vec::len),
        invitation: if owner == Some(true) {
            invitation(session)
        } else {
            None
        },
    })
}

fn retry_after(response: &Response) -> Duration {
    let header = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|h| h.to_str().ok());
    let seconds = header
        .and_then(|v| v.parse::<u64>().ok())
        .or_else(|| {
            let when = jiff::fmt::rfc2822::parse(header?)
                .ok()?
                .timestamp()
                .as_second();
            Some(
                when.saturating_sub(jiff::Timestamp::now().as_second())
                    .max(0) as u64,
            )
        })
        .unwrap_or(30);
    Duration::from_secs(seconds.max(1))
}

async fn response(
    response: Response,
    device: &str,
    operation: Operation,
) -> Result<Option<Session>, Failure> {
    match response.status() {
        StatusCode::NO_CONTENT | StatusCode::NOT_FOUND if operation == Operation::Read => Ok(None),
        StatusCode::OK | StatusCode::CREATED => {
            let body = response.json().await.map_err(|_| Failure::Unavailable)?;
            parse(&body, device).map(Some)
        }
        StatusCode::UNAUTHORIZED => Err(Failure::Access),
        StatusCode::FORBIDDEN => Err(Failure::Forbidden),
        StatusCode::TOO_MANY_REQUESTS => Err(Failure::RateLimited(retry_after(&response))),
        _ => Err(Failure::Unavailable),
    }
}

/// The only state-changing request is an explicitly requested Start. Use the
/// single-attempt client for it even though Spotify spells activation as GET.
pub async fn run(
    session: &librespot_core::Session,
    http: &Client,
    device: &str,
    soloist: &crate::soloist::Client,
    operation: Operation,
) -> Result<Option<Session>, Failure> {
    let login = session
        .login5()
        .auth_token()
        .await
        .map_err(|_| Failure::Access)?;
    let client_token = session
        .spclient()
        .client_token()
        .await
        .map_err(|_| Failure::Unavailable)?;
    let bearer = &login.access_token;
    let client_token = &client_token;
    resolve(operation, soloist.confirm_active(device), |op| async move {
        let endpoint = match op {
            Operation::Read => "current?alt=json",
            Operation::Start => "current_or_new?activate=true&alt=json",
        };
        let reply = http
            .get(format!("{SESSIONS}/{endpoint}"))
            .bearer_auth(bearer)
            .header("client-token", client_token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| Failure::Unavailable)?;
        response(reply, device, op).await
    })
    .await
}

async fn resolve<F: Future<Output = Result<Option<Session>, Failure>>>(
    operation: Operation,
    active: impl Future<Output = bool>,
    request: impl Fn(Operation) -> F,
) -> Result<Option<Session>, Failure> {
    let existing = request(Operation::Read).await?;
    if operation == Operation::Read || existing.is_some() {
        return Ok(existing);
    }
    // Recheck the actual receiver just before the write, never activate it.
    if !active.await {
        return Err(Failure::Device);
    }
    let uncertain = |error| match error {
        Failure::Unavailable => Failure::Unconfirmed,
        other => other,
    };
    let expected = request(Operation::Start).await.map_err(uncertain)?;
    let current = request(Operation::Read).await.map_err(uncertain)?;
    match (&expected, &current) {
        (Some(a), Some(b)) if a.id == b.id => Ok(current),
        _ => Err(Failure::Unconfirmed),
    }
}

#[cfg(any(test, feature = "demo"))]
pub(crate) fn demo_session() -> Session {
    Session {
        id: "demo".into(),
        owner: Some(true),
        participants: Some(1),
        invitation: Some("https://example.invalid/jam/demo".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    async fn jam_start_is_single_attempt_and_requires_matching_confirmation() {
        use std::cell::RefCell;
        for (replies, steps, success) in [
            (
                vec![Ok(None), Ok(Some(demo_session())), Ok(Some(demo_session()))],
                3,
                true,
            ),
            (vec![Ok(Some(demo_session()))], 1, true),
            (vec![Err(Failure::Forbidden)], 1, false),
            (vec![Ok(None), Err(Failure::Unavailable)], 2, false),
            (vec![Ok(None), Ok(Some(demo_session())), Ok(None)], 3, false),
            (
                vec![
                    Ok(None),
                    Ok(Some(demo_session())),
                    Err(Failure::RateLimited(Duration::from_secs(60))),
                ],
                3,
                false,
            ),
            (
                vec![
                    Ok(None),
                    Ok(Some(demo_session())),
                    Ok(Some(Session {
                        id: "different".into(),
                        ..demo_session()
                    })),
                ],
                3,
                false,
            ),
        ] {
            let replies = RefCell::new(replies.into_iter());
            let ops = RefCell::new(Vec::new());
            let result = resolve(Operation::Start, async { true }, |op| {
                ops.borrow_mut().push(op);
                std::future::ready(replies.borrow_mut().next().expect("unplanned request"))
            })
            .await;
            assert_eq!(result.is_ok(), success);
            assert!(
                ops.into_inner() == [Operation::Read, Operation::Start, Operation::Read][..steps]
            );
        }
        let reads = std::cell::Cell::new(0);
        let result = resolve(Operation::Start, async { false }, |op| {
            assert!(op == Operation::Read);
            reads.set(reads.get() + 1);
            std::future::ready(Ok(None))
        })
        .await;
        assert!(matches!(result, Err(Failure::Device)));
        assert_eq!(reads.get(), 1);
    }

    #[tokio::test]
    async fn jam_http_responses_distinguish_absence_from_restrictions() {
        for (status, expected) in [
            (401, Failure::Access),
            (403, Failure::Forbidden),
            (429, Failure::RateLimited(Duration::from_secs(120))),
            (500, Failure::Unavailable),
            (200, Failure::Unavailable),
        ] {
            let reply = http::Response::builder()
                .status(status)
                .header("Retry-After", "120")
                .body("invalid json")
                .unwrap()
                .into();
            assert_eq!(
                response(reply, "soloist", Operation::Read).await.err(),
                Some(expected)
            );
        }
        for status in [204, 404] {
            let reply = || {
                http::Response::builder()
                    .status(status)
                    .body("")
                    .unwrap()
                    .into()
            };
            assert!(matches!(
                response(reply(), "soloist", Operation::Read).await,
                Ok(None)
            ));
            assert!(
                response(reply(), "soloist", Operation::Start)
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    fn owns_link_from_join_uri_only_and_can_omit_host_device() {
        let body = json!({"session":{"session_id":"internal","is_session_owner":true,"session_members":[{},{}],"join_session_uri":"spotify:socialsession:invite-1"}});
        let jam = parse(&body, "soloist").unwrap();
        assert_eq!(jam.participants, Some(2));
        assert_eq!(
            jam.invitation.as_deref(),
            Some("https://open.spotify.com/socialsession/invite-1")
        );
        assert!(parse(&json!({}), "soloist").is_err());
    }
    #[test]
    fn does_not_share_other_sessions_or_unsafe_invites() {
        let mut body =
            json!({"session_id":"internal","join_session_url":"https://spotify.link/example"});
        for role in [Value::Bool(false), Value::Null] {
            body["is_session_owner"] = role;
            assert!(parse(&body, "soloist").unwrap().invitation.is_none());
        }
        body["is_session_owner"] = true.into();
        assert!(parse(&body, "soloist").unwrap().invitation.is_some());
        for url in [
            "http://spotify.link/test",
            "https://evil.test/socialsession/test",
            "https://open.spotify.com/track/test",
            "https://spotify.link@evil.test/test",
            "https://spotify.link:80/test",
        ] {
            body["join_session_url"] = url.into();
            assert!(parse(&body, "soloist").unwrap().invitation.is_none());
        }
        body["join_session_uri"] = "spotify:socialsession:../../foo".into();
        assert!(parse(&body, "soloist").unwrap().invitation.is_none());
        body["host_active_device_id"] = "another".into();
        assert!(matches!(parse(&body, "soloist"), Err(Failure::Device)));
    }
}
