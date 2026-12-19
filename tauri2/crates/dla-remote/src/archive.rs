use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use dla_sign_in::{SessionToken, SignInFailure, SignInReceiver, Signer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use ureq::{Agent, Body, http::Response};
use zeroize::Zeroizing;

use crate::{
    error::{RemoteError, RemoteErrorKind},
    transport::{
        Credentials, Endpoint, EndpointError, JSON_TIMEOUT, MAX_RESPONSE_BYTES, PROTOCOL, basic,
        bearer, incompatible, invalid_response, read_limited, status_error, transport_error,
    },
};

const LIST_TIMEOUT: Duration = Duration::from_secs(60);
const RANGE_TIMEOUT: Duration = Duration::from_secs(180);
/// Ending a session waits this long at most; it is tried again later.
const END_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LISTING_BYTES: u64 = 32 << 20;
const MAX_TOKEN_BYTES: usize = 200;

/// Told the account whose session the receiver ended while a request used
/// it. The client has stopped using the session by then.
pub type SessionEnded = Arc<dyn Fn(&str) + Send + Sync>;

/// One file or folder of an archive listing. `path` is absolute in the
/// archive, such as `/dlsite/2013-01/RJ000111__x.zip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<String>,
    pub etag: Option<String>,
}

pub enum Fetched {
    Content { data: Vec<u8>, etag: Option<String> },
    NotModified,
}

pub enum RangeChunk {
    Data {
        data: Vec<u8>,
        total: u64,
        etag: Option<String>,
    },
    /// The file changed since its validator was recorded; start again from zero.
    Changed,
}

/// What the service reports after a sign-in.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ArchiveInfo {
    pub protocol: u32,
    /// The only folder the service serves, such as `/dlsite`.
    pub root: String,
    /// How many files one account may download at the same time.
    pub max_downloads: u32,
    /// Whether the service offers sign-in sessions; a receiver before them
    /// answers without the field.
    #[serde(default)]
    pub sessions: bool,
}

/// Why an account change (password, email, recovery) did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRefusal {
    /// The current password is wrong.
    Current,
    /// Too many attempts for this account; it has to wait.
    TooMany,
    /// A rule was broken: for passwords `too_short`, `too_long`, `same`,
    /// `invalid`; `invalid_email`; `code` for a wrong or expired reset code;
    /// `rejected` by SFTPGo. The detail is the server's own words.
    Rule {
        rule: String,
        detail: String,
    },
    /// This account may not make this change.
    NotAllowed,
    /// Signed in with a session token, which account requests do not take:
    /// they need the password.
    PasswordRequired,
    /// The server cannot do this, or not right now.
    Unavailable,
    Failed(RemoteError),
}

#[derive(Deserialize)]
struct Listing {
    path: String,
    entries: Vec<ListedEntry>,
}

#[derive(Deserialize)]
struct ListedEntry {
    name: String,
    size: u64,
    directory: bool,
    modified: Option<String>,
}

#[derive(Deserialize)]
struct AccountDetails {
    #[serde(default)]
    email: String,
}

#[derive(Deserialize)]
struct Refusal {
    #[serde(default)]
    reason: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct Issued {
    token: String,
    username: String,
    expires_at: String,
}

/// The client of the download service, and the one holder of what signs its
/// requests in: the typed password, kept only in memory, or a session token.
/// SFTPGo decides what the account may read.
pub struct ArchiveClient {
    agent: Agent,
    quick: Agent,
    base: String,
    self_test: bool,
    signer: Mutex<Option<Signer>>,
    ended: Mutex<Option<SessionEnded>>,
}

impl ArchiveClient {
    /// A client signed in with the typed password.
    pub fn new(endpoint: &Endpoint, credentials: Credentials) -> Result<Self, EndpointError> {
        let client = Self::signed_out(endpoint)?;
        client.hold(Signer::Password {
            account: credentials.username,
            password: credentials.password,
        });
        Ok(client)
    }

    /// A client that signs nothing in until it is given a signer.
    pub fn signed_out(endpoint: &Endpoint) -> Result<Self, EndpointError> {
        Ok(Self {
            agent: endpoint.agent()?,
            quick: endpoint.quick_agent(END_TIMEOUT)?,
            base: endpoint.base().trim_end_matches('/').to_owned(),
            self_test: endpoint.is_self_test(),
            signer: Mutex::new(None),
            ended: Mutex::new(None),
        })
    }

    pub fn is_self_test(&self) -> bool {
        self.self_test
    }

    /// Calls `ended` when the receiver answers that the session a request
    /// used has ended. The client has stopped using it by then.
    pub fn on_session_ended(&self, ended: SessionEnded) {
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = Some(ended);
    }

    pub fn signed_in_as(&self) -> Option<String> {
        self.held_account()
    }

    fn signer(&self) -> MutexGuard<'_, Option<Signer>> {
        self.signer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn authorization(&self) -> Result<Zeroizing<String>, RemoteError> {
        self.signer()
            .as_ref()
            .map(authorization)
            .ok_or_else(RemoteError::sign_in_required)
    }

    /// The answer to a request signed in with `used`. When the receiver says
    /// its session ended, the client stops using it and says so once.
    pub(crate) fn accepted<T>(
        &self,
        used: &str,
        answer: Result<T, RemoteError>,
    ) -> Result<T, RemoteError> {
        if let Err(error) = &answer
            && error.kind == RemoteErrorKind::SignInEnded
        {
            self.session_ended(used);
        }
        answer
    }

    fn session_ended(&self, used: &str) {
        let account = {
            let mut signer = self.signer();
            let current = signer.as_ref().is_some_and(|held| {
                matches!(held, Signer::Token(_)) && *authorization(held) == *used
            });
            current
                .then(|| signer.take())
                .flatten()
                .map(|held| held.account().to_owned())
        };
        let hook = self
            .ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let (Some(account), Some(hook)) = (account, hook) {
            hook(&account);
        }
    }

    /// Signs in: SFTPGo checks the password, and the service confirms it
    /// speaks this app's protocol.
    pub fn verify(&self) -> Result<ArchiveInfo, RemoteError> {
        let used = self.authorization()?;
        let info = self.accepted(&used, self.about(&used))?;
        Ok(info)
    }

    fn about(&self, authorization: &str) -> Result<ArchiveInfo, RemoteError> {
        let info: ArchiveInfo = self.get_json(&self.base, JSON_TIMEOUT, authorization)?;
        if info.protocol != PROTOCOL {
            return Err(incompatible());
        }
        Ok(info)
    }

    pub fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, RemoteError> {
        let wanted = normalize(path).ok_or_else(|| status_error(400, &[]))?;
        let used = self.authorization()?;
        let listing: Listing = self.accepted(
            &used,
            self.get_json(&self.url("list", &wanted), LIST_TIMEOUT, &used),
        )?;
        let folder = listing.path.trim_end_matches('/');
        if normalize(folder).as_deref() != Some(wanted.as_str()) {
            return Err(invalid_response());
        }
        Ok(listing
            .entries
            .into_iter()
            .filter(|entry| valid_name(&entry.name))
            .filter(|entry| normalize(&format!("{folder}/{}", entry.name)).is_some())
            .map(|entry| RemoteEntry {
                path: format!("{folder}/{}", entry.name),
                name: entry.name,
                is_dir: entry.directory,
                size: entry.size,
                modified: entry.modified,
                etag: None,
            })
            .collect())
    }

    /// Reads a whole small file. The service has no conditional requests, so
    /// every fetch returns the content; its Last-Modified is the validator.
    pub fn fetch(
        &self,
        path: &str,
        limit: u64,
        _if_none_match: Option<&str>,
    ) -> Result<Fetched, RemoteError> {
        let path = normalize(path).ok_or_else(|| status_error(400, &[]))?;
        let used = self.authorization()?;
        self.accepted(&used, self.fetch_with(&path, limit, &used))
    }

    fn fetch_with(
        &self,
        path: &str,
        limit: u64,
        authorization: &str,
    ) -> Result<Fetched, RemoteError> {
        let mut response = self
            .agent
            .get(self.url("file", path))
            .config()
            .timeout_global(Some(LIST_TIMEOUT))
            .build()
            .header("Authorization", authorization)
            .call()
            .map_err(|error| transport_error(&error))?;
        let status = response.status().as_u16();
        let data = read_limited(&mut response, limit)?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &data));
        }
        Ok(Fetched::Content {
            etag: header(&response, "last-modified"),
            data,
        })
    }

    /// Reads `length` bytes from `offset`. With a validator (the file's
    /// Last-Modified), `If-Range` makes the server refuse to mix two
    /// versions of a file.
    pub fn read_range(
        &self,
        path: &str,
        offset: u64,
        length: u64,
        etag: Option<&str>,
    ) -> Result<RangeChunk, RemoteError> {
        if length == 0 {
            return Err(invalid_response());
        }
        let path = normalize(path).ok_or_else(|| status_error(400, &[]))?;
        let used = self.authorization()?;
        self.accepted(&used, self.range_with(&path, offset, length, etag, &used))
    }

    fn range_with(
        &self,
        path: &str,
        offset: u64,
        length: u64,
        etag: Option<&str>,
        authorization: &str,
    ) -> Result<RangeChunk, RemoteError> {
        let mut request = self
            .agent
            .get(self.url("file", path))
            .config()
            .timeout_global(Some(RANGE_TIMEOUT))
            .build()
            .header("Authorization", authorization)
            .header("Range", format!("bytes={offset}-{}", offset + length - 1));
        if let Some(etag) = etag {
            request = request.header("If-Range", etag);
        }
        let mut response = request.call().map_err(|error| transport_error(&error))?;
        match response.status().as_u16() {
            206 => {
                let (start, total) = header(&response, "content-range")
                    .as_deref()
                    .and_then(content_range)
                    .ok_or_else(invalid_response)?;
                if start != offset {
                    return Err(invalid_response());
                }
                let modified = header(&response, "last-modified");
                if etag.is_some() && modified.as_deref() != etag {
                    return Ok(RangeChunk::Changed);
                }
                let data = read_limited(&mut response, length)?;
                let expected = length.min(total.saturating_sub(offset));
                if data.len() as u64 != expected {
                    return Err(RemoteError::new(
                        RemoteErrorKind::Connection,
                        "A download chunk ended early.",
                    ));
                }
                Ok(RangeChunk::Data {
                    etag: modified,
                    data,
                    total,
                })
            }
            200 | 416 => Ok(RangeChunk::Changed),
            status => {
                let body = read_limited(&mut response, 64 << 10).unwrap_or_default();
                Err(status_error(status, &body))
            }
        }
    }

    /// Changes this account's password. The client must carry the current
    /// password; SFTPGo accepts the new one at once, and the receiver ends
    /// every sign-in session of the account.
    pub fn change_password(&self, new_password: &str) -> Result<(), AccountRefusal> {
        let body = Zeroizing::new(
            serde_json::to_vec(&serde_json::json!({ "new_password": new_password }))
                .map_err(|_| AccountRefusal::Failed(invalid_response()))?,
        );
        self.account(AccountMethod::Post, "/account/password", &body)
            .map(|_| ())
    }

    /// The account's email address, where reset codes go, or "" without one.
    /// Signed in with a session token it is `PasswordRequired`.
    pub fn email(&self) -> Result<String, AccountRefusal> {
        let data = self.account(AccountMethod::Get, "/account", &[])?;
        email_of(&data)
    }

    /// Sets the email address ("" removes it). The client must carry the
    /// current password. Returns the address as saved.
    pub fn set_email(&self, email: &str) -> Result<String, AccountRefusal> {
        let body = serde_json::to_vec(&serde_json::json!({ "email": email }))
            .map_err(|_| AccountRefusal::Failed(invalid_response()))?;
        let data = self.account(AccountMethod::Put, "/account/email", &body)?;
        email_of(&data)
    }

    fn account(
        &self,
        method: AccountMethod,
        path: &str,
        body: &[u8],
    ) -> Result<Vec<u8>, AccountRefusal> {
        let authorization = self.authorization().map_err(AccountRefusal::Failed)?;
        account_request(
            &self.agent,
            method,
            &format!("{}{path}", self.base),
            Some(&authorization),
            body,
        )
    }

    fn url(&self, operation: &str, path: &str) -> String {
        let query: String = url::form_urlencoded::byte_serialize(path.as_bytes()).collect();
        format!("{}/{operation}?path={query}", self.base)
    }

    fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        timeout: Duration,
        authorization: &str,
    ) -> Result<T, RemoteError> {
        let response = self
            .agent
            .get(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Accept", "application/json")
            .header("Authorization", authorization)
            .call();
        json_answer(response, MAX_LISTING_BYTES)
    }

    fn session_request(
        &self,
        agent: &Agent,
        method: SessionMethod,
        path: &str,
        authorization: &str,
    ) -> Result<Vec<u8>, RemoteError> {
        let url = format!("{}{path}", self.base);
        let response = match method {
            SessionMethod::Get => agent.get(url).header("Authorization", authorization).call(),
            SessionMethod::Post => agent
                .post(url)
                .header("Authorization", authorization)
                .send_empty(),
            SessionMethod::Delete => agent
                .delete(url)
                .header("Authorization", authorization)
                .call(),
        };
        let mut response = response.map_err(|error| transport_error(&error))?;
        let status = response.status().as_u16();
        let data = read_limited(&mut response, MAX_RESPONSE_BYTES)?;
        if !(200..300).contains(&status) {
            return Err(status_error(status, &data));
        }
        Ok(data)
    }
}

#[derive(Clone, Copy)]
enum SessionMethod {
    Get,
    Post,
    Delete,
}

impl SignInReceiver for ArchiveClient {
    type Error = RemoteError;

    fn check_password(&self, account: &str, password: &str) -> Result<bool, RemoteError> {
        self.about(&basic(account, password))
            .map(|info| info.sessions)
    }

    fn open_session(&self, account: &str, password: &str) -> Result<SessionToken, RemoteError> {
        let data = self.session_request(
            &self.agent,
            SessionMethod::Post,
            "/session",
            &basic(account, password),
        )?;
        issued(&data)
    }

    fn swap(&self, token: &str) -> Result<SessionToken, RemoteError> {
        let data = self.session_request(
            &self.agent,
            SessionMethod::Post,
            "/session/swap",
            &bearer(token),
        )?;
        issued(&data)
    }

    fn check_token(&self, token: &str) -> Result<(), RemoteError> {
        self.session_request(&self.agent, SessionMethod::Get, "/session", &bearer(token))
            .map(drop)
    }

    fn end_session(&self, token: &str) -> Result<(), RemoteError> {
        self.session_request(
            &self.quick,
            SessionMethod::Delete,
            "/session",
            &bearer(token),
        )
        .map(drop)
    }

    fn end_every_session(&self) -> Result<(), RemoteError> {
        let used = self.authorization()?;
        // Not the quick agent: with a password the receiver asks SFTPGo first.
        let answer = self.session_request(&self.agent, SessionMethod::Delete, "/sessions", &used);
        self.accepted(&used, answer).map(drop)
    }

    fn hold(&self, signer: Signer) {
        *self.signer() = Some(signer);
    }

    fn release(&self) -> Option<Signer> {
        self.signer().take()
    }

    fn held_account(&self) -> Option<String> {
        self.signer()
            .as_ref()
            .map(|signer| signer.account().to_owned())
    }
}

fn authorization(signer: &Signer) -> Zeroizing<String> {
    match signer {
        Signer::Password { account, password } => basic(account, password),
        Signer::Token(session) => bearer(&session.token),
    }
}

fn json_answer<T: DeserializeOwned>(
    response: Result<Response<Body>, ureq::Error>,
    limit: u64,
) -> Result<T, RemoteError> {
    let mut response = response.map_err(|error| transport_error(&error))?;
    let status = response.status().as_u16();
    let data = read_limited(&mut response, limit)?;
    if !(200..300).contains(&status) {
        return Err(status_error(status, &data));
    }
    serde_json::from_slice(&data).map_err(|_| invalid_response())
}

/// A session the receiver issued, checked before anything keeps it.
fn issued(data: &[u8]) -> Result<SessionToken, RemoteError> {
    let Issued {
        token,
        username,
        expires_at,
    } = serde_json::from_slice(data).map_err(|_| invalid_response())?;
    let token = Zeroizing::new(token);
    let ends_at = OffsetDateTime::parse(&expires_at, &Rfc3339)
        .ok()
        .and_then(|at| u64::try_from(at.unix_timestamp()).ok())
        .filter(|at| *at > 0)
        .ok_or_else(invalid_response)?;
    let valid_token = !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid_token || username.trim().is_empty() || username.contains(['\n', '\r']) {
        return Err(invalid_response());
    }
    Ok(SessionToken {
        account: username,
        token,
        ends_at,
    })
}

/// Password recovery, which works without signing in.
pub struct Recovery {
    agent: Agent,
    base: String,
}

impl Recovery {
    pub fn new(endpoint: &Endpoint) -> Result<Self, EndpointError> {
        Ok(Self {
            agent: endpoint.agent()?,
            base: endpoint.base().trim_end_matches('/').to_owned(),
        })
    }

    /// Asks for a code. The answer is the same whether or not the account
    /// exists or has an email address.
    pub fn send_code(&self, username: &str) -> Result<(), AccountRefusal> {
        let body = serde_json::to_vec(&serde_json::json!({ "username": username }))
            .map_err(|_| AccountRefusal::Failed(invalid_response()))?;
        account_request(
            &self.agent,
            AccountMethod::Post,
            &format!("{}/account/forgot", self.base),
            None,
            &body,
        )
        .map(|_| ())
    }

    /// Sets a new password with the emailed code.
    pub fn reset(
        &self,
        username: &str,
        code: &str,
        new_password: &str,
    ) -> Result<(), AccountRefusal> {
        let body = Zeroizing::new(
            serde_json::to_vec(
                &serde_json::json!({ "username": username, "code": code, "new_password": new_password }),
            )
            .map_err(|_| AccountRefusal::Failed(invalid_response()))?,
        );
        account_request(
            &self.agent,
            AccountMethod::Post,
            &format!("{}/account/reset", self.base),
            None,
            &body,
        )
        .map(|_| ())
    }
}

#[derive(Clone, Copy)]
enum AccountMethod {
    Get,
    Put,
    Post,
}

fn account_request(
    agent: &Agent,
    method: AccountMethod,
    url: &str,
    authorization: Option<&Zeroizing<String>>,
    body: &[u8],
) -> Result<Vec<u8>, AccountRefusal> {
    let response = match method {
        AccountMethod::Get => {
            let request = agent
                .get(url)
                .config()
                .timeout_global(Some(JSON_TIMEOUT))
                .build()
                .header("Accept", "application/json");
            match authorization {
                Some(authorization) => request.header("Authorization", authorization.as_str()),
                None => request,
            }
            .call()
        }
        AccountMethod::Put | AccountMethod::Post => {
            let request = if matches!(method, AccountMethod::Put) {
                agent.put(url)
            } else {
                agent.post(url)
            }
            .config()
            .timeout_global(Some(JSON_TIMEOUT))
            .build()
            .header("Accept", "application/json")
            .header("Content-Type", "application/json");
            match authorization {
                Some(authorization) => request.header("Authorization", authorization.as_str()),
                None => request,
            }
            .send(body)
        }
    };
    let mut response = response.map_err(|error| AccountRefusal::Failed(transport_error(&error)))?;
    let status = response.status().as_u16();
    let data = read_limited(&mut response, MAX_RESPONSE_BYTES).map_err(AccountRefusal::Failed)?;
    if (200..300).contains(&status) {
        return Ok(data);
    }
    let refusal = serde_json::from_slice::<Refusal>(&data).ok();
    let reason = refusal
        .as_ref()
        .map_or("", |refusal| refusal.reason.as_str());
    Err(match (status, reason) {
        (401, _) if authorization.is_none() => AccountRefusal::Unavailable,
        (401, "password_required") => AccountRefusal::PasswordRequired,
        (401, _) => AccountRefusal::Current,
        (429, _) => AccountRefusal::TooMany,
        (403, "not_allowed") => AccountRefusal::NotAllowed,
        (422, rule) if !rule.is_empty() => AccountRefusal::Rule {
            rule: rule.to_owned(),
            detail: refusal.map(|refusal| refusal.error).unwrap_or_default(),
        },
        // A download service from before these requests answers 404 (or 405).
        (404 | 405, _) | (503, "unavailable") => AccountRefusal::Unavailable,
        _ => AccountRefusal::Failed(status_error(status, &data)),
    })
}

fn email_of(data: &[u8]) -> Result<String, AccountRefusal> {
    serde_json::from_slice::<AccountDetails>(data)
        .map(|details| details.email)
        .map_err(|_| AccountRefusal::Failed(invalid_response()))
}

fn header(response: &Response<Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Parses `bytes start-end/total`.
fn content_range(value: &str) -> Option<(u64, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (
        start.parse().ok()?,
        end.parse::<u64>().ok()?,
        total.parse().ok()?,
    );
    (start <= end && end < total).then_some((start, total))
}

/// An absolute archive path without `.` or `..` segments or empty names.
fn normalize(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Some("/".to_owned());
    }
    if !trimmed.starts_with('/') {
        return None;
    }
    trimmed.split('/').skip(1).all(valid_name).then_some(())?;
    let archive = trimmed == "/dlsite" || trimmed.starts_with("/dlsite/");
    let release =
        trimmed == "/releases/dla-downloader" || trimmed.starts_with("/releases/dla-downloader/");
    let legacy_overlay = trimmed == "/dlsite/_overlays"
        || trimmed.starts_with("/dlsite/_overlays/")
        || trimmed == "/dlsite/_overlays.json";
    ((archive || release) && !legacy_overlay).then(|| trimmed.to_owned())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute_without_dot_segments() {
        assert_eq!(
            normalize("/dlsite/2013-01/").as_deref(),
            Some("/dlsite/2013-01")
        );
        assert_eq!(normalize("/").as_deref(), Some("/"));
        for rejected in [
            "dlsite",
            "/dlsite/../etc",
            "/dlsite//x",
            "/dlsite/./x",
            "/a\\b",
        ] {
            assert_eq!(normalize(rejected), None, "{rejected}");
        }
    }

    #[test]
    fn content_ranges_are_checked() {
        assert_eq!(content_range("bytes 0-9/100"), Some((0, 100)));
        assert_eq!(content_range("bytes 90-99/100"), Some((90, 100)));
        assert_eq!(content_range("bytes 9-0/100"), None);
        assert_eq!(content_range("bytes 0-100/100"), None);
        assert_eq!(content_range("items 0-9/100"), None);
    }

    #[test]
    fn overlay_paths_never_enter_the_download_transport() {
        for path in [
            "/overlays",
            "/overlays/dlsite/index.json",
            "/dlsite/_overlays",
            "/dlsite/_overlays/pack.zip",
            "/dlsite/_overlays.json",
            "/releases/dla-launcher/app.zip",
            "/overlays%2Fdlsite/index.json",
        ] {
            assert!(normalize(path).is_none(), "{path}");
        }
        for path in [
            "/dlsite/2026-11/RJ123.zip",
            "/dlsite/_overlays-guide.txt",
            "/releases/dla-downloader/latest.json",
        ] {
            assert_eq!(normalize(path).as_deref(), Some(path));
        }
    }

    #[test]
    fn blocked_overlay_operations_do_not_open_a_connection() {
        let endpoint = Endpoint::self_test("http://127.0.0.1:1/v1").unwrap();
        let client = ArchiveClient::new(
            &endpoint,
            Credentials {
                username: "tier3".to_owned(),
                password: Zeroizing::new("test".to_owned()),
            },
        )
        .unwrap();
        let path = "/overlays/dlsite/index.json";
        assert_eq!(
            client.list(path).unwrap_err().kind,
            RemoteErrorKind::Status(400)
        );
        assert!(matches!(
            client.fetch(path, 1024, None),
            Err(RemoteError {
                kind: RemoteErrorKind::Status(400),
                ..
            })
        ));
        assert!(matches!(
            client.read_range(path, 0, 10, None),
            Err(RemoteError {
                kind: RemoteErrorKind::Status(400),
                ..
            })
        ));
    }
}
