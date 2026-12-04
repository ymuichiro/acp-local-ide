//! Local account provisioning, password verification, and server-owned sessions.

use crate::{access_files, store::Store};
use anyhow::{Context, Result, ensure};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

const ACCOUNT_FILE: &str = "web-account-v1.json";
const DEFAULT_LOGIN_BODY_LIMIT: usize = 8192;
const SESSION_LIFETIME: Duration = Duration::from_secs(12 * 60 * 60);
pub(crate) const SESSION_WINDOW: Duration = Duration::from_secs(11 * 60 * 60 + 30 * 60);
const RENEWAL_GRACE: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 128;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: usize = 10;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    id: String,
    password_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login_body_limit: Option<usize>,
}

impl Account {
    pub fn load(store: &Store) -> Result<Option<Self>> {
        let Some(bytes) = access_files::read(store, ACCOUNT_FILE)? else {
            return Ok(None);
        };
        let account: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid web account settings"))?;
        anyhow::ensure!(valid_id(&account.id), "invalid web account ID");
        let hash = PasswordHash::new(&account.password_hash)
            .map_err(|_| anyhow::anyhow!("invalid web password hash"))?;
        ensure!(
            hash.algorithm.as_str() == "argon2id"
                && hash.version == Some(19)
                && argon2::Params::try_from(&hash).ok()
                    == argon2::Params::new(19456, 2, 1, Some(32)).ok()
                && hash.salt.is_some()
                && hash.hash.is_some(),
            "unsupported web password hash"
        );
        Ok(Some(account))
    }

    pub fn set(store: &Store, id: String, password: &str) -> Result<()> {
        ensure!(
            valid_id(&id),
            "ID must contain 1–64 letters, digits, dots, dashes or underscores"
        );
        let salt = SaltString::encode_b64(&random_bytes::<16>()?)
            .map_err(|_| anyhow::anyhow!("could not encode password salt"))?;
        let password_hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|_| anyhow::anyhow!("could not hash password"))?
            .to_string();
        // JSON can escape one password byte as six bytes. Leave room for
        // the ID and other JSON syntax while keeping normal login bodies bounded.
        let capacity: usize = password.len().saturating_mul(6).saturating_add(128);
        let login_body_limit: Option<usize> = (capacity > DEFAULT_LOGIN_BODY_LIMIT)
            .then(|| capacity.checked_next_power_of_two().unwrap_or(capacity));
        access_files::write(
            store,
            ACCOUNT_FILE,
            &serde_json::to_vec(&Self {
                id,
                password_hash,
                login_body_limit,
            })?,
        )
    }

    fn verifies(&self, id: &str, password: &str) -> bool {
        PasswordHash::new(&self.password_hash).is_ok_and(|hash| {
            let valid = Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok();
            valid && bool::from(self.id.as_bytes().ct_eq(id.as_bytes()))
        })
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

struct Session {
    digest: [u8; 32],
    id: uuid::Uuid,
    host: String,
    expires: Instant,
    absolute: Instant,
    rotated: bool,
}

struct State {
    closed: bool,
    sessions: Vec<Session>,
    attempts: VecDeque<(Instant, u64)>,
    next_attempt: u64,
}

pub struct Authentication {
    account: Option<Arc<Account>>,
    state: Mutex<State>,
    verifiers: Arc<Semaphore>,
    changes: tokio::sync::watch::Sender<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoginError {
    Unavailable,
    Invalid,
    Limited,
}

impl Default for Authentication {
    fn default() -> Self {
        Self::new(None)
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).context("secure random number generator unavailable")?;
    Ok(bytes)
}

fn random_secret() -> Result<String> {
    use std::fmt::Write;
    let mut secret = String::with_capacity(64);
    for byte in random_bytes::<32>()? {
        write!(&mut secret, "{byte:02x}")?;
    }
    Ok(secret)
}

fn digest_secret(secret: &str) -> Result<[u8; 32]> {
    ensure!(
        secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid credential"
    );
    Ok(Sha256::digest(secret.as_bytes()).into())
}

fn find_valid(sessions: &[Session], digest: &[u8; 32], now: Instant) -> Option<usize> {
    sessions
        .iter()
        .position(|item| item.expires > now && bool::from(item.digest.ct_eq(digest)))
}

impl Authentication {
    pub(crate) fn new(account: Option<Account>) -> Self {
        let (changes, _) = tokio::sync::watch::channel(0);
        Self {
            account: account.map(Arc::new),
            state: Mutex::new(State {
                closed: false,
                sessions: Vec::new(),
                attempts: VecDeque::new(),
                next_attempt: 0,
            }),
            verifiers: Arc::new(Semaphore::new(2)),
            changes,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("authentication state unavailable"))
    }

    pub(crate) fn login_body_limit(&self) -> usize {
        self.account
            .as_ref()
            .and_then(|account| account.login_body_limit)
            .unwrap_or(DEFAULT_LOGIN_BODY_LIMIT)
    }

    pub(crate) async fn login(
        &self,
        host: &str,
        id: String,
        password: Zeroizing<String>,
    ) -> Result<String, LoginError> {
        let account = self.account.clone().ok_or(LoginError::Unavailable)?;
        let permit = self
            .verifiers
            .clone()
            .try_acquire_owned()
            .map_err(|_| LoginError::Limited)?;
        let attempt = {
            let mut state = self.lock().map_err(|_| LoginError::Unavailable)?;
            if state.closed {
                return Err(LoginError::Unavailable);
            }
            let now = Instant::now();
            while state
                .attempts
                .front()
                .is_some_and(|(started, _)| now.duration_since(*started) >= ATTEMPT_WINDOW)
            {
                state.attempts.pop_front();
            }
            if state.attempts.len() >= MAX_ATTEMPTS {
                return Err(LoginError::Limited);
            }
            let attempt = state.next_attempt;
            state.next_attempt = attempt.wrapping_add(1);
            state.attempts.push_back((now, attempt));
            attempt
        };
        if !valid_id(&id) {
            return Err(LoginError::Invalid);
        }
        let valid = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            account.verifies(&id, &password)
        })
        .await
        .map_err(|_| LoginError::Unavailable)?;
        if !valid {
            return Err(LoginError::Invalid);
        }
        // Reserve space before hashing and release it for a verified login.
        // Keep failures and concurrent verifications in the shared limit.
        self.lock()
            .map_err(|_| LoginError::Unavailable)?
            .attempts
            .retain(|(_, tracked)| *tracked != attempt);
        self.issue_session(host, Instant::now())
            .map_err(|_| LoginError::Unavailable)
    }

    /// Provision a session in-process. The authentication route only calls
    /// this after verifying a password. No network route can mint one directly.
    pub fn issue_session(&self, host: &str, now: Instant) -> Result<String> {
        let mut state = self.lock()?;
        ensure!(!state.closed, "authentication state closed");
        state.sessions.retain(|session| session.expires > now);
        let token = random_secret()?;
        let session = Session {
            digest: digest_secret(&token)?,
            id: uuid::Uuid::new_v4(),
            host: host.to_owned(),
            expires: now + SESSION_WINDOW,
            absolute: now + SESSION_LIFETIME,
            rotated: false,
        };
        ensure!(
            state.sessions.len() < MAX_SESSIONS,
            "too many browser sessions"
        );
        state.sessions.push(session);
        Ok(token)
    }

    pub fn authenticate(&self, token: &str, now: Instant) -> Result<Instant> {
        self.authenticate_inner(token, None, now)
            .map(|(expires, _)| expires)
    }

    pub(crate) fn stream_deadline(&self, token: &str, now: Instant) -> Result<(Instant, bool)> {
        self.authenticate_inner(token, None, now)
    }

    pub(crate) fn authenticate_at_host(
        &self,
        token: &str,
        host: &str,
        now: Instant,
    ) -> Result<Instant> {
        self.authenticate_inner(token, Some(host), now)
            .map(|(expires, _)| expires)
    }

    fn authenticate_inner(
        &self,
        token: &str,
        host: Option<&str>,
        now: Instant,
    ) -> Result<(Instant, bool)> {
        let digest = digest_secret(token)?;
        let state = self.lock()?;
        let index =
            find_valid(&state.sessions, &digest, now).context("invalid or expired session")?;
        let session = &state.sessions[index];
        ensure!(
            host.is_none_or(|host| host == session.host),
            "invalid session host"
        );
        Ok((session.expires, session.expires < session.absolute))
    }

    /// Rotate once per token and briefly retain the old token for the
    /// event-stream handoff. The original login's deadline is fixed.
    pub fn renew(&self, token: &str, now: Instant) -> Result<String> {
        let old_digest = digest_secret(token)?;
        let new_token = random_secret()?;
        let new_digest = digest_secret(&new_token)?;
        let mut state = self.lock()?;
        state.sessions.retain(|item| item.expires > now);
        ensure!(
            state.sessions.len() < MAX_SESSIONS,
            "too many browser sessions"
        );
        let index =
            find_valid(&state.sessions, &old_digest, now).context("invalid or expired session")?;
        let current = &mut state.sessions[index];
        ensure!(!current.rotated, "session has already rotated");
        ensure!(current.expires < current.absolute, "sign in again");
        let next = Session {
            digest: new_digest,
            id: current.id,
            host: current.host.clone(),
            expires: (now + SESSION_WINDOW).min(current.absolute),
            absolute: current.absolute,
            rotated: false,
        };
        ensure!(next.expires > current.expires, "session renewal is not due");
        current.expires = current.expires.min(now + RENEWAL_GRACE);
        current.rotated = true;
        state.sessions.push(next);
        drop(state);
        self.notify();
        Ok(new_token)
    }

    pub(crate) fn logout(&self, token: &str, now: Instant) -> Result<()> {
        let digest = digest_secret(token)?;
        let mut state = self.lock()?;
        let index =
            find_valid(&state.sessions, &digest, now).context("invalid or expired session")?;
        let id = state.sessions[index].id;
        state.sessions.retain(|item| item.id != id);
        drop(state);
        self.notify();
        Ok(())
    }

    pub fn revoke_all(&self) -> Result<()> {
        let mut state = self.lock()?;
        state.closed = true;
        state.sessions.clear();
        drop(state);
        self.notify();
        Ok(())
    }

    fn notify(&self) {
        self.changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

pub(crate) fn validate_origin(
    expected_host: &str,
    host: Option<&str>,
    origin: Option<&str>,
    fetch_site: Option<&str>,
    require_origin: bool,
) -> Result<()> {
    ensure!(host == Some(expected_host), "invalid Host");
    match origin {
        Some(value) => ensure!(
            value == format!("https://{expected_host}"),
            "invalid Origin"
        ),
        None if require_origin => anyhow::bail!("Origin is required"),
        None => {}
    }
    if let Some(site) = fetch_site {
        ensure!(
            matches!(site, "same-origin" | "none"),
            "cross-origin request"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renewal_is_bounded_and_logout_closes_old_and_new_tokens() -> Result<()> {
        let auth = Authentication::default();
        let now = Instant::now();
        let host = "127.0.0.1:4317";
        let original = auth.issue_session(host, now)?;
        assert!(auth.authenticate_at_host(&original, host, now).is_ok());
        assert!(
            auth.authenticate_at_host(&original, "127.0.0.1:4318", now)
                .is_err()
        );
        let renewed_at = now + SESSION_WINDOW - Duration::from_secs(10);
        assert_eq!(
            auth.stream_deadline(&original, renewed_at)?,
            (now + SESSION_WINDOW, true)
        );
        let replacement = auth.renew(&original, renewed_at)?;
        assert_eq!(
            auth.authenticate(&replacement, renewed_at)?,
            now + SESSION_LIFETIME
        );
        assert_eq!(
            auth.stream_deadline(&replacement, renewed_at)?,
            (now + SESSION_LIFETIME, false)
        );
        assert!(auth.renew(&original, renewed_at).is_err());
        assert!(
            auth.authenticate(&replacement, now + SESSION_LIFETIME)
                .is_err()
        );
        auth.logout(&original, renewed_at)?;
        assert!(auth.authenticate(&original, renewed_at).is_err());
        assert!(auth.authenticate(&replacement, renewed_at).is_err());
        auth.revoke_all()?;
        assert!(auth.issue_session(host, renewed_at).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn login_limit_also_counts_malformed_attempts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let password = "synthetic test password";
        Account::set(&store, "fixture".into(), password)?;
        let auth = Authentication::new(Account::load(&store)?);
        let host = "127.0.0.1:4317";
        assert!(
            auth.login(host, "fixture".into(), Zeroizing::new(password.into()))
                .await
                .is_ok()
        );
        for _ in 0..MAX_ATTEMPTS {
            assert_eq!(
                auth.login(host, "".into(), Zeroizing::new(password.into()))
                    .await,
                Err(LoginError::Invalid)
            );
        }
        assert_eq!(
            auth.login(host, "fixture".into(), Zeroizing::new(password.into()))
                .await,
            Err(LoginError::Limited)
        );
        Ok(())
    }
}
