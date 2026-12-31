//! Opaque access and refresh tokens, stored as Argon2id verifiers.
//!
//! A token is 32 bytes from the OS CSPRNG, handed to the caller once as lowercase
//! hex. There is no JWT and no signed envelope, so the value is not decodable by
//! anyone, including this process: the only way to learn what a token is for is
//! to match it against a stored verifier.
//!
//! Storage per token row is the Argon2id PHC string, the device id, the kind, the
//! scope set and three timestamps. The plaintext exists in caller memory from
//! mint until it is written to the client, and nowhere else. `Debug` is
//! hand-written to print `<redacted>` so a stray `dbg!` or a struct in a log line
//! cannot leak a bearer.
//!
//! Verification re-reads the rows every time. That is the point: a revoke or a
//! rotation is visible to the very next check, with no cache to serve a retired
//! token. The one cache is a short negative cache for a value that matched no
//! row at all: a missing token cannot become valid, and without it a client
//! retrying the wrong bearer every few seconds makes the daemon run Argon2 over
//! every stored verifier on every retry.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use time::OffsetDateTime;
use uuid::Uuid;

use crate::auth::store::{AuthStore, NewToken};
use crate::auth::{
    AuthError, ScopeSet, format_timestamp, hash_secret, now, parse_timestamp, random_bytes,
    verify_secret,
};
use crate::db::Db;

/// Bytes of entropy in a token.
pub const TOKEN_BYTES: usize = 32;

/// Characters in a token's hex spelling.
pub const TOKEN_HEX_LEN: usize = TOKEN_BYTES * 2;

/// Access token lifetime: one hour.
pub const ACCESS_TTL: Duration = Duration::from_secs(60 * 60);

/// Refresh token lifetime: thirty days, per device.
pub const REFRESH_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long a retired verifier keeps its row before it is swept.
///
/// This MUST exceed [`RotationGrace::window`], and it is what actually decides whether a
/// retired refresh token can still answer: the sweep deletes the row, and a deleted row
/// cannot be verified inside any grace. Ten minutes was the number, and it silently capped
/// the rotation grace at ten minutes however the grace was written - widening one without
/// the other would have changed nothing.
///
/// The cost of a long window is stored hashes, not authority: these rows are retired, so
/// the only thing they can still do is answer a refresh inside the grace. Sweeping is
/// best effort, so the set stays bounded in practice.
pub const RETIRED_GRACE: Duration = Duration::from_secs(25 * 60 * 60);

/// Which token this is. Stored, so a refresh token cannot be used as an access
/// token even if it leaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// Short-lived, presented on every request.
    Access,
    /// Long-lived, presented only to the rotation endpoint.
    Refresh,
}

impl TokenKind {
    /// The storage spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Access => "access",
            Self::Refresh => "refresh",
        }
    }

    /// Parse the storage spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "access" => Some(Self::Access),
            "refresh" => Some(Self::Refresh),
            _ => None,
        }
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Who asked for the mint. `admin` requires [`TokenOrigin::Loopback`] or
/// [`TokenOrigin::PairedAdmin`], and both are claims a caller can only make at a
/// point where a person decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOrigin {
    /// A paired device: scopes are the device defaults, never `admin`.
    Device,
    /// A paired device whose pairing code was minted with the administration box
    /// ticked. The operator made that decision once, at mint time, and the code
    /// carried it here; this origin is how the token says so.
    PairedAdmin,
    /// The loopback onboarding surface or `eris setup`.
    Loopback,
}

impl TokenOrigin {
    /// The audit actor for this origin. A paired device is a device whichever
    /// box was ticked, so both device origins log the same actor.
    #[must_use]
    pub const fn actor(self) -> &'static str {
        match self {
            Self::Device | Self::PairedAdmin => "device",
            Self::Loopback => "loopback",
        }
    }

    /// Whether this origin may mint a token that carries `admin`.
    #[must_use]
    pub const fn may_mint_admin(self) -> bool {
        matches!(self, Self::PairedAdmin | Self::Loopback)
    }
}

/// How long each kind lives. The default is the documented policy; tests set a
/// zero TTL to mint an already-expired token instead of sleeping.
#[derive(Debug, Clone, Copy)]
pub struct TokenPolicy {
    /// Access token lifetime.
    pub access_ttl: Duration,
    /// Refresh token lifetime.
    pub refresh_ttl: Duration,
    /// Whether a successful verification pushes the expiry forward.
    ///
    /// On (the default), a token is renewed the first time it is presented with
    /// less than half its lifetime left, so a device that is used at all keeps
    /// working indefinitely and never has to be re-paired. A device that goes
    /// away still expires: the window slides on use, it does not vanish. Off is
    /// the pre-1.4.6 behaviour, where the clock only ever ran down.
    pub sliding: bool,
}

impl Default for TokenPolicy {
    fn default() -> Self {
        Self {
            access_ttl: ACCESS_TTL,
            refresh_ttl: REFRESH_TTL,
            sliding: true,
        }
    }
}

impl TokenPolicy {
    /// A policy with one overridden access lifetime.
    #[must_use]
    pub const fn with_access_ttl(access_ttl: Duration) -> Self {
        Self {
            access_ttl,
            refresh_ttl: REFRESH_TTL,
            sliding: true,
        }
    }

    /// The lifetime of one kind under this policy.
    #[must_use]
    const fn ttl_of(&self, kind: TokenKind) -> Duration {
        match kind {
            TokenKind::Access => self.access_ttl,
            TokenKind::Refresh => self.refresh_ttl,
        }
    }
}

/// A token that was just minted. The value is readable exactly once, by the
/// caller that has to hand it to the client.
#[derive(Clone)]
pub struct MintedToken {
    token: String,
    token_id: String,
    device_id: String,
    kind: TokenKind,
    expires_at: OffsetDateTime,
}

impl MintedToken {
    /// The bearer value, lowercase hex.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// The row id, which is safe to log and to audit.
    #[must_use]
    pub fn token_id(&self) -> &str {
        &self.token_id
    }

    /// The device this token belongs to.
    #[must_use]
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Which kind it is.
    #[must_use]
    pub fn kind(&self) -> TokenKind {
        self.kind
    }

    /// When it stops verifying.
    #[must_use]
    pub fn expires_at(&self) -> OffsetDateTime {
        self.expires_at
    }
}

impl fmt::Debug for MintedToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MintedToken")
            .field("token", &"<redacted>")
            .field("token_id", &self.token_id)
            .field("device_id", &self.device_id)
            .field("kind", &self.kind)
            .field("expires_at", &format_timestamp(self.expires_at))
            .finish()
    }
}

/// An access and refresh pair minted together. This is what a fresh pair or a
/// rotation hands back.
#[derive(Debug)]
pub struct MintedPair {
    /// The short-lived token.
    pub access: MintedToken,
    /// The long-lived token.
    pub refresh: MintedToken,
}

/// A token that matched a stored verifier and passed every status check.
#[derive(Debug, Clone)]
pub struct VerifiedToken {
    token_id: String,
    device_id: String,
    kind: TokenKind,
    scope: ScopeSet,
    expires_at: OffsetDateTime,
}

impl VerifiedToken {
    /// The row id.
    #[must_use]
    pub fn token_id(&self) -> &str {
        &self.token_id
    }

    /// The device the token belongs to.
    #[must_use]
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The kind that matched.
    #[must_use]
    pub fn kind(&self) -> TokenKind {
        self.kind
    }

    /// What it is allowed to do.
    #[must_use]
    pub fn scope(&self) -> ScopeSet {
        self.scope
    }

    /// When it expires.
    #[must_use]
    pub fn expires_at(&self) -> OffsetDateTime {
        self.expires_at
    }
}

/// The token surface: mint, verify, rotate, revoke.
pub struct TokenService {
    store: AuthStore,
    policy: TokenPolicy,
}

/// How long a retired refresh token still answers.
pub struct RotationGrace;

impl RotationGrace {
    /// A day: long enough that a client which never received its replacement token can
    /// still recover, rather than being locked out of its own daemon.
    ///
    /// Sixty seconds was the number, justified as "long enough for a retry or a second
    /// lane to land". That is the wrong shape for the failure that actually happens.
    /// Rotation retires the presented token immediately and returns the replacement in
    /// the response - so a phone that loses that response, which is ordinary when the
    /// VPN link blips during launch, is left holding a token this daemon has already
    /// retired and a replacement it never saw. Sixty seconds covers a race between two
    /// callers; it does not cover the operator picking the phone up again in five
    /// minutes, and the client's response to the resulting 401 is to discard the pairing.
    ///
    /// The cost is bounded and asymmetric. A retired token that leaks is usable for a day
    /// instead of a minute, on a listener that is already loopback or a private VPN and
    /// already requires the access token for everything else. A phone that cannot reach
    /// its own daemon until somebody re-pairs it by hand is the worse failure, and it is
    /// the one that was happening.
    #[must_use]
    pub fn window() -> time::Duration {
        time::Duration::hours(24)
    }
}

/// How long a presented value known to match no verifier stays in the negative
/// cache. Long enough that one client retrying a stale bearer does not repeat the
/// scan, short enough that a newly stored verifier is never mistaken for it.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);

type NegativeCache = Mutex<HashMap<(TokenKind, [u8; TOKEN_BYTES]), Instant>>;

fn negative_cache() -> &'static NegativeCache {
    static CACHE: OnceLock<NegativeCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether this exact value was just proven to match no stored verifier.
fn recently_rejected(kind: TokenKind, bytes: &[u8; TOKEN_BYTES]) -> bool {
    let Ok(mut cache) = negative_cache().lock() else {
        return false;
    };
    let now = Instant::now();
    cache.retain(|_, expires| *expires > now);
    cache
        .get(&(kind, *bytes))
        .is_some_and(|expires| *expires > now)
}

/// Remember that a presented value matched no verifier, and for how long.
fn remember_rejected(kind: TokenKind, bytes: &[u8; TOKEN_BYTES]) {
    let Ok(mut cache) = negative_cache().lock() else {
        return;
    };
    let now = Instant::now();
    cache.retain(|_, expires| *expires > now);
    if cache.len() >= 4096 {
        cache.clear();
    }
    cache.insert((kind, *bytes), now + NEGATIVE_CACHE_TTL);
}

impl TokenService {
    /// The default policy.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self::with_policy(db, TokenPolicy::default())
    }

    /// An explicit policy. Tests use this with a zero TTL.
    #[must_use]
    pub fn with_policy(db: Db, policy: TokenPolicy) -> Self {
        Self {
            store: AuthStore::new(db),
            policy,
        }
    }

    /// The store underneath, for a caller that needs the audit trail or the
    /// device rows.
    #[must_use]
    pub fn store(&self) -> &AuthStore {
        &self.store
    }

    /// Insert a device and return its id. A pairing flow calls this once per
    /// device, then mints tokens for it.
    pub fn register_device(&self, name: &str, platform: &str) -> Result<String, AuthError> {
        self.store.register_device(name, platform)
    }

    /// Mint one short-lived access token.
    pub fn mint_access(
        &self,
        device_id: &str,
        scope: ScopeSet,
        origin: TokenOrigin,
    ) -> Result<MintedToken, AuthError> {
        self.mint(device_id, TokenKind::Access, scope, origin)
    }

    /// Mint one long-lived refresh token.
    pub fn mint_refresh(
        &self,
        device_id: &str,
        scope: ScopeSet,
        origin: TokenOrigin,
    ) -> Result<MintedToken, AuthError> {
        self.mint(device_id, TokenKind::Refresh, scope, origin)
    }

    /// Mint an access and refresh pair. A pairing flow calls this once.
    pub fn mint_pair(
        &self,
        device_id: &str,
        scope: ScopeSet,
        origin: TokenOrigin,
    ) -> Result<MintedPair, AuthError> {
        let access = self.mint(device_id, TokenKind::Access, scope, origin)?;
        let refresh = self.mint(device_id, TokenKind::Refresh, scope, origin)?;
        self.store
            .audit(origin.actor(), "auth.tokens_minted", Some(device_id))?;
        Ok(MintedPair { access, refresh })
    }

    /// Verify an access token. Every check reads the row again, so a revoke or a
    /// rotation between two calls is visible to the second call.
    pub fn verify_access(&self, presented: &str) -> Result<VerifiedToken, AuthError> {
        self.verify(presented, TokenKind::Access)
    }

    /// Verify a refresh token.
    pub fn verify_refresh(&self, presented: &str) -> Result<VerifiedToken, AuthError> {
        self.verify(presented, TokenKind::Refresh)
    }

    /// Delete the verifier rows that can no longer answer a live token, and
    /// that were retired at least `grace` ago. Returns how many rows went.
    ///
    /// Verification reads every row so a retired token answers "revoked"
    /// rather than "unknown"; each such row is then a hash on every device
    /// request, and the daemon only gets slower the longer it runs. The boot
    /// path and a successful rotation both call this, which keeps the set to
    /// the tokens that are still live plus the last `grace` of retirements.
    pub fn prune_dead_tokens(&self, grace: Duration) -> Result<usize, AuthError> {
        let grace = time::Duration::seconds(i64::try_from(grace.as_secs()).unwrap_or(i64::MAX));
        self.store.prune_dead_tokens(now() - grace)
    }

    /// Retire the presented refresh token and mint a new pair for the same
    /// device and the same scope set.
    ///
    /// The old row is rotated first: if the rotate update loses a race, the mint
    /// never happens and the caller gets a revoked token error rather than a
    /// second live pair.
    pub fn rotate(&self, presented_refresh: &str) -> Result<MintedPair, AuthError> {
        let verified = self.verify_refresh(presented_refresh)?;
        // Already retired inside the grace window: the row is the same token,
        // and the caller needs a live pair more than the daemon needs to refuse
        // it. Minting again is what keeps a device paired through a race.
        let _ = self.store.mark_token_rotated(&verified.token_id, &now())?;
        let origin = if verified.scope.has_admin() {
            TokenOrigin::Loopback
        } else {
            TokenOrigin::Device
        };
        let access = self.mint(
            &verified.device_id,
            TokenKind::Access,
            verified.scope,
            origin,
        )?;
        let refresh = self.mint(
            &verified.device_id,
            TokenKind::Refresh,
            verified.scope,
            origin,
        )?;
        // One live family per device, whatever raced to get here.
        //
        // Both lanes of a racing refresh verify inside `RotationGrace` and both
        // mint, which measurably leaves two live refresh rows for one phone. This
        // retires the siblings so the newly minted token is the only live one. It
        // runs after the mint, never before: a failure here must not cost the caller
        // the pair it just earned, and the sweep is best effort for the same reason
        // the retired-row prune is.
        if let Err(error) =
            self.store
                .retire_sibling_refresh_tokens(&verified.device_id, &refresh.token_id, &now())
        {
            tracing::warn!(%error, "could not retire a superseded refresh grant");
        }
        self.store
            .audit(origin.actor(), "auth.rotate", Some(&verified.device_id))?;
        // A device that refreshes hourly retires two rows on every refresh, and
        // every retired row is a hash on every later verification. Sweeping them
        // here keeps that set to the tokens that are still live. Best effort: a
        // failed sweep must not fail a rotation that already happened.
        if let Err(error) = self.prune_dead_tokens(RETIRED_GRACE) {
            tracing::warn!(%error, "could not sweep retired rows");
        }
        Ok(MintedPair { access, refresh })
    }

    /// Revoke every live token of one device and the device itself. Returns how
    /// many tokens were retired. The effect is immediate: the next verification
    /// of any of them fails.
    pub fn revoke_device(&self, device_id: &str) -> Result<usize, AuthError> {
        self.store.revoke_device(device_id)
    }

    /// Delete one device row and every token it owned, for good. Unlike a
    /// revoke there is no row left afterwards, so the audit line is the only
    /// record that it existed.
    pub fn delete_device(&self, device_id: &str) -> Result<(), AuthError> {
        self.store.delete_device(device_id)
    }

    /// Delete every device that is already revoked. Returns how many went.
    pub fn delete_revoked_devices(&self) -> Result<usize, AuthError> {
        self.store.delete_revoked_devices()
    }

    /// Revoke one token by row id.
    pub fn revoke_token(&self, token_id: &str) -> Result<(), AuthError> {
        if !self.store.mark_token_revoked(token_id, &now())? {
            return Err(AuthError::TokenRejected);
        }
        self.store
            .audit("loopback", "auth.revoke_token", Some(token_id))
    }

    /// Mint one token and write its verifier.
    fn mint(
        &self,
        device_id: &str,
        kind: TokenKind,
        scope: ScopeSet,
        origin: TokenOrigin,
    ) -> Result<MintedToken, AuthError> {
        if scope.is_empty() {
            return Err(AuthError::EmptyScope);
        }
        if scope.has_admin() && !origin.may_mint_admin() {
            return Err(AuthError::AdminScopeRequiresLoopback);
        }
        match self.store.device(device_id)? {
            None => return Err(AuthError::UnknownDevice),
            Some(device) if device.revoked_at.is_some() => return Err(AuthError::DeviceRevoked),
            Some(_) => {}
        }

        let bytes = random_bytes::<TOKEN_BYTES>()?;
        let token_hash = hash_secret(&bytes)?;
        let ttl = match kind {
            TokenKind::Access => self.policy.access_ttl,
            TokenKind::Refresh => self.policy.refresh_ttl,
        };
        let expires_at = now() + ttl;
        let token_id = Uuid::now_v7().to_string();
        self.store.insert_token(&NewToken {
            id: token_id.clone(),
            device_id: device_id.to_owned(),
            kind,
            token_hash,
            scope,
            expires_at,
        })?;

        Ok(MintedToken {
            token: hex::encode(bytes),
            token_id,
            device_id: device_id.to_owned(),
            kind,
            expires_at,
        })
    }

    /// The expiry to report for a token that just verified: the stored one, or a
    /// fresh full lifetime when the sliding policy says the window is half gone.
    ///
    /// A failed write is not a failed verification. The token did verify, so the
    /// caller is told the old expiry rather than being refused over a bookkeeping
    /// update; the next presentation tries again.
    fn renewed(
        &self,
        token_id: &str,
        kind: TokenKind,
        expires_at: OffsetDateTime,
    ) -> Result<OffsetDateTime, AuthError> {
        if !self.policy.sliding {
            return Ok(expires_at);
        }
        let ttl = self.policy.ttl_of(kind);
        let at = now();
        // Half the lifetime is the renewal point. For an access token that is
        // thirty minutes; for a refresh token fifteen days.
        if expires_at - at > ttl / 2 {
            return Ok(expires_at);
        }
        let renewed = at + ttl;
        if self.store.slide_token_expiry(token_id, renewed)? {
            return Ok(renewed);
        }
        Ok(expires_at)
    }

    /// Match the presented value against every stored verifier and then apply
    /// the status checks, in an order that keeps a retired token retired.
    fn verify(&self, presented: &str, expected: TokenKind) -> Result<VerifiedToken, AuthError> {
        let bytes = decode_token(presented)?;
        if recently_rejected(expected, &bytes) {
            return Err(AuthError::TokenRejected);
        }
        for row in self.store.token_rows()? {
            if !verify_secret(&bytes, &row.token_hash)? {
                continue;
            }
            // A token retired moments ago is not a stranger: it is the second
            // lane of one phone, or a retry whose answer was lost in flight.
            // Refusing it logs a paired device out over a race it cannot see, so
            // a rotation within the grace window still verifies.
            let recently_rotated = match row.rotated_at.as_deref() {
                Some(at) => {
                    let retired = parse_timestamp(at)?;
                    now() - retired <= RotationGrace::window()
                }
                None => false,
            };
            if row.revoked_at.is_some() || (row.rotated_at.is_some() && !recently_rotated) {
                return Err(AuthError::TokenRevoked);
            }
            // Contrast test: a token minted by a different daemon instance is not
            // a credential here, even when its bytes are a stored verifier's
            // preimage - which is only possible if the row was copied, restored
            // from another install, or forged against a stolen hash. Null means
            // the row predates the binding, and a live phone is never locked out
            // by an upgrade.
            if let Some(minted_for) = row.minted_for.as_deref()
                && let Some(ours) = crate::auth::daemon_identity()
                && minted_for != ours
            {
                return Err(AuthError::ForeignToken);
            }
            let expires_at = parse_timestamp(&row.expires_at)?;
            if now() >= expires_at {
                return Err(AuthError::TokenExpired);
            }
            if let Some(device) = self.store.device(&row.device_id)?
                && device.revoked_at.is_some()
            {
                return Err(AuthError::DeviceRevoked);
            }
            let kind = TokenKind::parse(&row.kind).ok_or(AuthError::CorruptRow {
                what: "auth_tokens.kind",
            })?;
            if kind != expected {
                return Err(AuthError::TokenWrongKind { expected });
            }
            let scope = ScopeSet::from_storage(&row.scope)?;
            // Sliding expiry, after every status check has passed: a token that
            // is presented while it still works is pushed back to a full
            // lifetime, but only once it is more than half spent. Renewing on
            // every request would be a write per request for no gain, and
            // renewing before the checks would let a revoked row stay alive.
            let expires_at = self.renewed(&row.id, kind, expires_at)?;
            return Ok(VerifiedToken {
                token_id: row.id,
                device_id: row.device_id,
                kind,
                scope,
                expires_at,
            });
        }
        remember_rejected(expected, &bytes);
        Err(AuthError::TokenRejected)
    }
}

/// The presented value, checked for shape before a single hash is compared.
fn decode_token(presented: &str) -> Result<[u8; TOKEN_BYTES], AuthError> {
    let trimmed = presented.trim();
    if trimmed.len() != TOKEN_HEX_LEN || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AuthError::TokenMalformed);
    }
    let decoded = hex::decode(trimmed).map_err(|_| AuthError::TokenMalformed)?;
    decoded.try_into().map_err(|_| AuthError::TokenMalformed)
}

// Tests live at module level (not in a `mod tests`) so the reported name is
// exactly `auth::token::<name>`.

/// A racing refresh leaves ONE live family, not two.
///
/// Two callers rotating the same refresh token inside `RotationGrace` both verify
/// and both mint, which measurably left two live refresh rows for a single device.
/// Each orphan is a credential nobody holds that still verifies, and every one is
/// another hash on every later device request. Measured on the live daemon as six
/// rotations in 2.5 seconds, which is what a second `ErisClient` actor does.
///
/// The loser must still recover: its own token was rotated moments ago, so it
/// verifies inside the grace window and can rotate again.
#[cfg(test)]
#[test]
fn a_racing_refresh_leaves_one_live_family() {
    use crate::auth::{ScopeSet, TokenOrigin};
    use crate::db::Db;

    use super::TokenService;

    let service = TokenService::new(Db::open_in_memory().expect("in-memory database"));
    let device = service
        .register_device("race-phone", "ios")
        .expect("a device");
    let first = service
        .mint_pair(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("a pair");

    // Two lanes rotate the same token, as two actor instances do.
    let lane_a = service.rotate(first.refresh.token()).expect("lane A");
    let lane_b = service.rotate(first.refresh.token()).expect("lane B");

    let live_refresh = |service: &TokenService, device: &str| {
        service
            .store()
            .token_rows()
            .expect("rows")
            .iter()
            .filter(|row| {
                row.device_id == device
                    && row.kind == "refresh"
                    && row.revoked_at.is_none()
                    && row.rotated_at.is_none()
            })
            .count()
    };
    assert_eq!(
        live_refresh(&service, &device),
        1,
        "one device needs one live refresh family, not one per racing lane"
    );

    // The surviving family is the newer one, and it works.
    service
        .verify_refresh(lane_b.refresh.token())
        .expect("the winner is live");

    // The loser recovers rather than being logged out: its token was retired a
    // moment ago, so it still answers inside the grace window.
    service
        .verify_refresh(lane_a.refresh.token())
        .expect("the loser is not a stranger inside the window");

    // And a further rotation off the loser's lane still yields a working pair,
    // which is what keeps a phone paired through the race instead of asking to
    // be paired again.
    let recovered = service
        .rotate(lane_a.refresh.token())
        .expect("the loser can rotate again");
    service
        .verify_access(recovered.access.token())
        .expect("its new access token works");
}

#[cfg(test)]
#[test]
fn mint_then_verify_ok() {
    use crate::auth::{Scope, ScopeSet};
    use crate::db::Db;

    use super::{TokenKind, TokenOrigin, TokenService};

    let service = TokenService::new(Db::open_in_memory().expect("in-memory database"));
    let device = service.register_device("phone", "ios").expect("device");
    let minted = service
        .mint_access(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("mint an access token");

    assert_eq!(minted.token().len(), 64, "32 random bytes as lowercase hex");
    assert!(
        minted.token().bytes().all(|byte| byte.is_ascii_hexdigit()),
        "the bearer is hex"
    );
    assert_eq!(minted.kind(), TokenKind::Access);

    let verified = service
        .verify_access(minted.token())
        .expect("a fresh token verifies");
    assert_eq!(verified.device_id(), device);
    assert_eq!(verified.kind(), TokenKind::Access);
    assert_eq!(verified.token_id(), minted.token_id());
    assert!(verified.scope().contains(Scope::Chat));

    let rendered = format!("{minted:?}");
    assert!(
        !rendered.contains(minted.token()),
        "Debug must redact the token value: {rendered}"
    );
}

#[cfg(test)]
#[test]
fn expired_is_rejected() {
    use crate::auth::ScopeSet;
    use crate::db::Db;

    use super::{TokenOrigin, TokenPolicy, TokenService};

    let policy = TokenPolicy {
        access_ttl: Duration::ZERO,
        ..TokenPolicy::default()
    };
    let service = TokenService::with_policy(Db::open_in_memory().expect("db"), policy);
    let device = service.register_device("phone", "ios").expect("device");
    let minted = service
        .mint_access(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("mint");

    let refused = service
        .verify_access(minted.token())
        .expect_err("an expired access token must not verify");
    assert_eq!(refused.code(), "token_expired");
}

#[cfg(test)]
#[test]
fn revoked_is_rejected_immediately() {
    use crate::auth::ScopeSet;
    use crate::db::Db;

    use super::{TokenOrigin, TokenService};

    let service = TokenService::new(Db::open_in_memory().expect("db"));
    let phone = service.register_device("phone", "ios").expect("device");
    let laptop = service.register_device("laptop", "linux").expect("device");
    let phone_pair = service
        .mint_pair(&phone, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("pair");
    let laptop_pair = service
        .mint_pair(&laptop, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("pair");

    assert_eq!(
        service.revoke_device(&phone).expect("revoke"),
        2,
        "both live tokens of that device are revoked"
    );

    // No sleep and no grace period: the very next verification is a reject.
    assert_eq!(
        service
            .verify_access(phone_pair.access.token())
            .expect_err("access token revoked")
            .code(),
        "token_revoked"
    );
    assert_eq!(
        service
            .verify_refresh(phone_pair.refresh.token())
            .expect_err("refresh token revoked")
            .code(),
        "token_revoked"
    );
    assert_eq!(
        service
            .verify_access(phone_pair.access.token())
            .expect_err("still revoked, no cache")
            .code(),
        "token_revoked"
    );

    // Another device is untouched by that revoke.
    service
        .verify_access(laptop_pair.access.token())
        .expect("the other device still works");

    // Rotation retires the presented refresh token, and answers its second lane
    // for a grace window: a phone that refreshed twice through two paths must
    // not be logged out by the race.
    let rotated = service.rotate(laptop_pair.refresh.token()).expect("rotate");
    service
        .verify_refresh(laptop_pair.refresh.token())
        .expect("a token retired a moment ago still answers inside the window");

    // Past the window it is a stranger again. The row is aged directly because
    // the test cannot wait a minute.
    let aged =
        format_timestamp(crate::auth::now() - RotationGrace::window() - time::Duration::seconds(1));
    service
        .store
        .age_rotated_rows_for_test(&aged)
        .expect("age the retired rows");
    assert_eq!(
        service
            .verify_refresh(laptop_pair.refresh.token())
            .expect_err("a retired token past the window is refused")
            .code(),
        "token_revoked"
    );
    service
        .verify_access(rotated.access.token())
        .expect("the new access token works");
    service
        .verify_refresh(rotated.refresh.token())
        .expect("the new refresh token works");

    // A revoked device cannot mint its way out with a fresh token.
    assert_eq!(
        service
            .mint_access(&phone, ScopeSet::device_default(), TokenOrigin::Device)
            .expect_err("a revoked device cannot mint")
            .code(),
        "device_revoked"
    );
}

#[cfg(test)]
#[test]
fn a_swept_verifier_stops_being_hashed_and_the_live_pair_survives() {
    use crate::auth::ScopeSet;
    use crate::db::Db;

    use super::{TokenOrigin, TokenService};

    let service = TokenService::new(Db::open_in_memory().expect("db"));
    let device = service.register_device("phone", "ios").expect("device");
    let pair = service
        .mint_pair(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("pair");
    let rotated = service.rotate(pair.refresh.token()).expect("rotate");

    // The retired refresh row is what the sweep exists for. Zero grace makes the
    // just-retired row eligible, so this asserts the delete rather than waiting
    // ten minutes for it.
    let removed = service
        .prune_dead_tokens(Duration::ZERO)
        .expect("prune retired verifiers");
    assert!(removed >= 1, "the rotated refresh row must be swept");
    assert_eq!(
        service
            .verify_refresh(pair.refresh.token())
            .expect_err("a swept row is unknown")
            .code(),
        "token_invalid"
    );

    // What is still live is the pair the rotation minted, and only that.
    service
        .verify_access(rotated.access.token())
        .expect("the new access token still verifies");
    service
        .verify_refresh(rotated.refresh.token())
        .expect("the new refresh token still verifies");
}

#[cfg(test)]
#[test]
fn a_sweep_never_deletes_a_live_row() {
    use crate::auth::ScopeSet;
    use crate::db::Db;

    use super::{TokenOrigin, TokenService};

    let service = TokenService::new(Db::open_in_memory().expect("db"));
    let device = service.register_device("phone", "ios").expect("device");
    let pair = service
        .mint_pair(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("pair");

    // Nothing is retired yet: neither the access row nor the refresh row may go.
    let removed = service
        .prune_dead_tokens(Duration::ZERO)
        .expect("prune nothing");
    assert_eq!(removed, 0, "a live pair must survive a sweep");
    service
        .verify_access(pair.access.token())
        .expect("access still verifies");
    service
        .verify_refresh(pair.refresh.token())
        .expect("refresh still verifies");
}

#[cfg(test)]
#[test]
fn a_token_more_than_half_spent_is_renewed_on_use() {
    use crate::auth::ScopeSet;
    use crate::auth::store::AuthStore;
    use crate::db::Db;

    use super::{TokenOrigin, TokenService, format_timestamp};

    let db = Db::open_in_memory().expect("db");
    let service = TokenService::new(db.clone());
    let device = service.register_device("phone", "ios").expect("device");
    let minted = service
        .mint_access(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("mint");
    let original = minted.expires_at();

    // Twenty minutes left of a one-hour lifetime: past the halfway point, so the
    // next presentation is the one that renews it.
    let soon = crate::auth::now() + Duration::from_secs(20 * 60);
    AuthStore::new(db.clone())
        .db()
        .with_conn(|conn| {
            conn.execute(
                "UPDATE auth_tokens SET expires_at = ?2 WHERE id = ?1",
                rusqlite::params![minted.token_id(), format_timestamp(soon)],
            )
        })
        .expect("age the row");

    let verified = service.verify_access(minted.token()).expect("verify");
    assert!(
        verified.expires_at() > original,
        "a used token is pushed back to a full lifetime: {} vs {}",
        verified.expires_at(),
        original
    );

    // The renewal is a write, not a claim about the returned value: reading the
    // row again shows the same later expiry.
    let stored = AuthStore::new(db)
        .token_rows()
        .expect("rows")
        .into_iter()
        .find(|row| row.id == minted.token_id())
        .expect("the row");
    assert_eq!(
        stored.expires_at,
        format_timestamp(verified.expires_at()),
        "the row carries the renewed expiry"
    );
}

#[cfg(test)]
#[test]
fn a_freshly_minted_token_is_not_rewritten_on_every_use() {
    use crate::auth::ScopeSet;
    use crate::db::Db;

    use super::{TokenOrigin, TokenService};

    let service = TokenService::new(Db::open_in_memory().expect("db"));
    let device = service.register_device("phone", "ios").expect("device");
    let minted = service
        .mint_access(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("mint");

    // A token with most of its life left reports exactly the expiry it was
    // minted with, and goes on doing so. Renewing here would be a write per
    // request for nothing.
    for _ in 0..3 {
        let verified = service.verify_access(minted.token()).expect("verify");
        assert_eq!(
            verified.expires_at(),
            minted.expires_at(),
            "a young token keeps its window"
        );
    }
}

#[cfg(test)]
#[test]
fn sliding_can_be_turned_off_and_a_retired_token_is_never_resurrected() {
    use crate::auth::ScopeSet;
    use crate::auth::store::AuthStore;
    use crate::db::Db;

    use super::{TokenOrigin, TokenPolicy, TokenService, format_timestamp};

    let db = Db::open_in_memory().expect("db");
    let pinned = TokenService::with_policy(
        db.clone(),
        TokenPolicy {
            sliding: false,
            ..TokenPolicy::default()
        },
    );
    let device = pinned.register_device("phone", "ios").expect("device");
    let minted = pinned
        .mint_access(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("mint");
    let soon = crate::auth::now() + Duration::from_secs(20 * 60);
    AuthStore::new(db.clone())
        .db()
        .with_conn(|conn| {
            conn.execute(
                "UPDATE auth_tokens SET expires_at = ?2 WHERE id = ?1",
                rusqlite::params![minted.token_id(), format_timestamp(soon)],
            )
        })
        .expect("age the row");

    let verified = pinned.verify_access(minted.token()).expect("verify");
    assert_eq!(
        verified.expires_at(),
        soon,
        "with sliding off the clock only runs down"
    );

    // A revoked row is refused before the renewal point is ever considered, so
    // aging it cannot be used to bring it back.
    let sliding = TokenService::new(db);
    sliding.revoke_token(minted.token_id()).expect("revoke");
    assert_eq!(
        sliding
            .verify_access(minted.token())
            .expect_err("revoked stays revoked")
            .code(),
        "token_revoked"
    );
}

#[cfg(test)]
#[test]
fn a_token_minted_by_another_daemon_is_refused() {
    use crate::auth::{AuthError, ScopeSet};
    use crate::db::Db;

    use super::{TokenOrigin, TokenService};

    let db = Db::open_in_memory().expect("in-memory database");
    let service = TokenService::new(db.clone());
    let device = service.register_device("phone", "ios").expect("device");
    let minted = service
        .mint_access(&device, ScopeSet::device_default(), TokenOrigin::Device)
        .expect("mint");
    assert!(service.verify_access(minted.token()).is_ok());

    // The row a copy of this database would carry back from another install.
    db.with_conn(|conn| {
        conn.execute("UPDATE auth_tokens SET minted_for = 'not-this-machine'", [])?;
        Ok(())
    })
    .expect("rebind");

    match service.verify_access(minted.token()) {
        Err(AuthError::ForeignToken) => {}
        other => panic!("expected a foreign-token refusal, got {other:?}"),
    }
}
