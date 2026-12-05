use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::altcha::{Altcha, UsedChallenges};
use crate::config::Config;
use crate::error::ApiError;
use crate::password;
use crate::profiles::UploadLimits;
use crate::storage::ProfileStore;
use crate::ratelimit::Limiter;

pub const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);
pub const LOGIN_FAILS_PER_IP: usize = 10;
pub const LOGIN_FAILS_PER_USERNAME: usize = 5;
pub const SIGNUP_WINDOW: Duration = Duration::from_secs(60 * 60);
pub const SIGNUPS_PER_IP: usize = 5;
pub const MATCH_WINDOW: Duration = Duration::from_secs(10 * 60);
pub const MATCHES_PER_IP: usize = 60;
/// Each argon2 hash holds ~19 MiB; cap how many run at once.
const MAX_CONCURRENT_HASHES: usize = 4;

#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub cfg: Config,
    pub db: PgPool,
    pub altcha: Altcha,
    pub used_challenges: UsedChallenges,
    /// Failed logins (and wrong "current password" entries) per client IP.
    pub login_ip: Limiter,
    /// Failed logins (and wrong "current password" entries) per lower-cased username.
    pub login_user: Limiter,
    /// Successful sign-ups per client IP.
    pub signup_ip: Limiter,
    /// "Find profiles for this file" requests per client IP.
    pub match_ip: Limiter,
    /// Profile uploads per account and per IP (3/hour, 10/day).
    pub upload_limits: UploadLimits,
    /// Uploaded profile files on disk.
    pub store: ProfileStore,
    hash_slots: Semaphore,
    /// Verified against when the username doesn't exist, so the response time
    /// doesn't reveal whether an account exists.
    dummy_hash: String,
}

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    pub fn new(cfg: Config, db: PgPool) -> Self {
        let dummy_hash = password::hash(&crate::cookie::new_token()).expect("argon2 works");
        AppState(Arc::new(Inner {
            altcha: Altcha::new(cfg.altcha_key.clone()),
            store: ProfileStore::new(cfg.profile_dir.clone()),
            cfg,
            db,
            used_challenges: UsedChallenges::new(200_000),
            login_ip: Limiter::new(LOGIN_FAILS_PER_IP, LOGIN_WINDOW),
            login_user: Limiter::new(LOGIN_FAILS_PER_USERNAME, LOGIN_WINDOW),
            signup_ip: Limiter::new(SIGNUPS_PER_IP, SIGNUP_WINDOW),
            match_ip: Limiter::new(MATCHES_PER_IP, MATCH_WINDOW),
            upload_limits: UploadLimits::new(),
            hash_slots: Semaphore::new(MAX_CONCURRENT_HASHES),
            dummy_hash,
        }))
    }

    pub async fn hash_password(&self, pw: String) -> Result<String, ApiError> {
        let _slot = self.hash_slots.acquire().await.map_err(|_| ApiError::internal())?;
        tokio::task::spawn_blocking(move || password::hash(&pw))
            .await
            .map_err(|_| ApiError::internal())?
            .map_err(|e| {
                tracing::error!(error = %e, "password hashing failed");
                ApiError::internal()
            })
    }

    /// `phc = None` (unknown user) still does a full verification against a dummy hash.
    pub async fn verify_password(&self, pw: String, phc: Option<String>) -> Result<bool, ApiError> {
        let _slot = self.hash_slots.acquire().await.map_err(|_| ApiError::internal())?;
        let known = phc.is_some();
        let phc = phc.unwrap_or_else(|| self.dummy_hash.clone());
        let ok = tokio::task::spawn_blocking(move || password::verify(&pw, &phc))
            .await
            .map_err(|_| ApiError::internal())?;
        Ok(ok && known)
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
