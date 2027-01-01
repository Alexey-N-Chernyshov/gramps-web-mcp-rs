// Copyright 2026 Alexey Chernyshov
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! One-time upload links (HTTP transport only): `create_upload_link` hands the
//! MCP client a URL carrying a random ticket, and `PUT <url>` with the raw
//! file bytes creates the media record (or replaces an existing one's file)
//! without the model having to write the file out as base64 text.
//!
//! The ticket is the only credential the upload request carries, so this
//! module owns everything that makes that safe: tickets are 256 random bits,
//! looked up by their SHA-256 (never compared byte by byte, never stored or
//! logged in clear), single use, short-lived, kept in memory only, and bound
//! to the `GrampsClient` of whoever asked for the link — the upload acts as
//! that Gramps user and can do nothing but this one write. The HTTP side
//! (route, `Host`/`Origin` checks, size-limited body read) is in `route`.

mod route;

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use base64::Engine as _;
use rand::Rng;
use url::Url;

use crate::{
    client::{self, GrampsClient},
    models::Handle,
    tools::{get, media},
};

pub use route::{redact_uri, router, router_with_timeouts, RequestGuard, Timeouts};

/// How long a link can be used after `create_upload_link` returned it.
pub const TICKET_TTL: Duration = Duration::from_secs(10 * 60);

/// How long a ticket's outcome stays readable through `get_upload_status`
/// once the link itself has expired (used or not).
const RESULT_RETENTION: Duration = Duration::from_secs(60 * 60);

/// Links one Gramps user may hold that are still waiting for (or receiving)
/// their upload.
const MAX_OPEN_PER_USER: usize = 10;
/// Same, for the whole server.
const MAX_OPEN_TOTAL: usize = 100;
/// Uploads one Gramps user may have in flight (ticket consumed, outcome not
/// recorded yet) at the same time. Lower than the server's total, so that one
/// user's slow or stalled uploads never keep everyone else out.
const MAX_UPLOADING_PER_USER: usize = 2;
/// Same, for the whole server: bounds what the route can hold in memory to
/// this many times `MCP_MAX_MEDIA_BYTES`.
const MAX_UPLOADING_TOTAL: usize = 3;
/// Tickets remembered per Gramps user, finished ones included. Past this,
/// that user's oldest finished ticket is forgotten.
const MAX_ENTRIES_PER_USER: usize = 50;
/// Tickets remembered by the whole server. Past this, the oldest finished
/// ticket is forgotten, whoever it belonged to.
const MAX_ENTRIES: usize = 1000;

/// What an upload does once its bytes have arrived.
#[derive(Debug, Clone, Default)]
pub struct UploadTarget {
    pub description: Option<String>,
    pub mime: Option<String>,
    pub is_private: Option<bool>,
    /// Replace this existing media object's file instead of creating a record.
    pub replace_handle: Option<Handle>,
}

enum Phase {
    /// Issued, not used yet. Holds what the upload will need: the identity to
    /// act as, and what to do with the bytes.
    Pending {
        client: Box<GrampsClient>,
        target: UploadTarget,
    },
    /// Consumed by an upload that hasn't finished yet.
    Uploading,
    Done(serde_json::Value),
    Failed {
        reason: String,
        /// Set when a media record exists despite the failure (file stored,
        /// metadata not applied).
        handle: Option<Handle>,
    },
    /// Never used within its time.
    Expired,
}

impl Phase {
    fn is_open(&self) -> bool {
        matches!(self, Phase::Pending { .. } | Phase::Uploading)
    }
}

struct Entry {
    /// Gramps user ID (`GrampsClient::user_id`) of whoever asked for the link.
    owner: String,
    issued: Instant,
    phase: Phase,
}

/// A ticket's state as `get_upload_status` reports it.
#[derive(Debug, PartialEq)]
pub enum TicketStatus {
    Pending {
        expires_in: Duration,
    },
    Uploading,
    Done(serde_json::Value),
    Failed {
        reason: String,
        handle: Option<Handle>,
    },
    Expired,
}

#[derive(Debug, PartialEq)]
enum IssueError {
    TooManyForUser,
    TooManyOverall,
}

/// Why a presented ticket can't start an upload.
#[derive(Debug, PartialEq)]
enum BeginError {
    Unknown,
    Expired,
    AlreadyUsed,
    /// Too many uploads in flight. The ticket is left as it was: the same
    /// link works once there is room.
    Busy,
}

/// The ticket table. Every method takes `now` so expiry can be tested without
/// sleeping; nothing here does I/O, and the lock around it is never held
/// across an `.await`.
struct Tickets {
    ttl: Duration,
    /// Keyed by the SHA-256 (hex) of the ticket: the ticket itself is not kept,
    /// and a lookup never compares secret bytes one by one.
    entries: HashMap<String, Entry>,
}

fn ticket_key(ticket: &str) -> String {
    media::compute_sha256_hex(ticket.as_bytes())
}

fn new_ticket() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

impl Tickets {
    /// Forgets tickets past their retention, and marks unused ones past their
    /// time as expired (which also drops the client they were holding).
    fn sweep(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.entries
            .retain(|_, entry| now.duration_since(entry.issued) < ttl + RESULT_RETENTION);
        for entry in self.entries.values_mut() {
            if matches!(entry.phase, Phase::Pending { .. })
                && now.duration_since(entry.issued) >= ttl
            {
                entry.phase = Phase::Expired;
            }
        }
    }

    fn forget_oldest_finished(&mut self, owner: Option<&str>) -> bool {
        let oldest = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.phase.is_open())
            .filter(|(_, entry)| owner.is_none_or(|owner| entry.owner == owner))
            .min_by_key(|(_, entry)| entry.issued)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(key) => self.entries.remove(&key).is_some(),
            None => false,
        }
    }

    fn issue(
        &mut self,
        now: Instant,
        owner: &str,
        client: GrampsClient,
        target: UploadTarget,
    ) -> Result<String, IssueError> {
        self.sweep(now);

        let open = |entry: &&Entry| entry.phase.is_open();
        if self
            .entries
            .values()
            .filter(open)
            .filter(|entry| entry.owner == owner)
            .count()
            >= MAX_OPEN_PER_USER
        {
            return Err(IssueError::TooManyForUser);
        }
        if self.entries.values().filter(open).count() >= MAX_OPEN_TOTAL {
            return Err(IssueError::TooManyOverall);
        }

        // Open tickets are capped above, so past these sizes there is always
        // a finished one to forget.
        while self
            .entries
            .values()
            .filter(|entry| entry.owner == owner)
            .count()
            >= MAX_ENTRIES_PER_USER
        {
            if !self.forget_oldest_finished(Some(owner)) {
                break;
            }
        }
        while self.entries.len() >= MAX_ENTRIES {
            if !self.forget_oldest_finished(None) {
                break;
            }
        }

        let ticket = new_ticket();
        self.entries.insert(
            ticket_key(&ticket),
            Entry {
                owner: owner.to_string(),
                issued: now,
                phase: Phase::Pending {
                    client: Box::new(client),
                    target,
                },
            },
        );
        Ok(ticket)
    }

    /// Consumes a ticket: from here on it can never start another upload,
    /// whatever happens to this one. The one refusal that leaves a valid
    /// ticket usable is [`BeginError::Busy`].
    fn begin(
        &mut self,
        now: Instant,
        ticket: &str,
    ) -> Result<(String, String, GrampsClient, UploadTarget), BeginError> {
        self.sweep(now);
        let key = ticket_key(ticket);
        let owner = match self.entries.get(&key) {
            None => return Err(BeginError::Unknown),
            Some(entry) => match entry.phase {
                Phase::Pending { .. } => entry.owner.as_str(),
                Phase::Expired => return Err(BeginError::Expired),
                _ => return Err(BeginError::AlreadyUsed),
            },
        };
        // An upload holds its whole file in memory until it is written, so
        // only so many run at once. A request that finds no room leaves its
        // ticket untouched rather than queueing with a ticket already spent.
        let uploading = |entry: &&Entry| matches!(entry.phase, Phase::Uploading);
        let in_flight = self.entries.values().filter(uploading);
        if in_flight.clone().count() >= MAX_UPLOADING_TOTAL
            || in_flight.filter(|entry| entry.owner == owner).count() >= MAX_UPLOADING_PER_USER
        {
            return Err(BeginError::Busy);
        }

        let entry = self.entries.get_mut(&key).ok_or(BeginError::Unknown)?;
        match std::mem::replace(&mut entry.phase, Phase::Uploading) {
            Phase::Pending { client, target } => Ok((key, entry.owner.clone(), *client, target)),
            Phase::Expired => {
                entry.phase = Phase::Expired;
                Err(BeginError::Expired)
            }
            other => {
                entry.phase = other;
                Err(BeginError::AlreadyUsed)
            }
        }
    }

    /// Records an upload's outcome. A ticket that was forgotten in the
    /// meantime (retention) simply has nowhere to record it.
    fn finish(&mut self, key: &str, outcome: Phase) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.phase = outcome;
        }
    }

    /// `None` for a ticket this table doesn't hold *for this owner*: unknown,
    /// forgotten, and someone else's all look the same.
    fn status(&mut self, now: Instant, owner: &str, ticket: &str) -> Option<TicketStatus> {
        self.sweep(now);
        let entry = self.entries.get(&ticket_key(ticket))?;
        if entry.owner != owner {
            return None;
        }
        Some(match &entry.phase {
            Phase::Pending { .. } => TicketStatus::Pending {
                expires_in: self.ttl.saturating_sub(now.duration_since(entry.issued)),
            },
            Phase::Uploading => TicketStatus::Uploading,
            Phase::Done(result) => TicketStatus::Done(result.clone()),
            Phase::Failed { reason, handle } => TicketStatus::Failed {
                reason: reason.clone(),
                handle: handle.clone(),
            },
            Phase::Expired => TicketStatus::Expired,
        })
    }
}

struct Inner {
    /// Public base URL, no trailing slash: links are `{base_url}/upload/{ticket}`.
    base_url: String,
    /// Path component of the base URL (`""` or e.g. `"/mcp"`): where the route
    /// is mounted, the same way the OAuth routes follow their issuer's path.
    route_prefix: String,
    max_bytes: u64,
    tickets: Mutex<Tickets>,
}

/// The server's upload links: issues tickets for `create_upload_link`,
/// answers `get_upload_status`, and is what the `PUT` route consumes them
/// from. Cheap to clone; all clones share one in-memory table, which a
/// restart empties.
#[derive(Clone)]
pub struct UploadLinks {
    inner: Arc<Inner>,
}

impl UploadLinks {
    pub fn new(public_url: &Url, max_bytes: u64) -> Self {
        Self::with_ttl(public_url, max_bytes, TICKET_TTL)
    }

    /// Like [`UploadLinks::new`] with another link lifetime than
    /// [`TICKET_TTL`], for tests that need a link to expire.
    pub fn with_ttl(public_url: &Url, max_bytes: u64, ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                base_url: public_url.as_str().trim_end_matches('/').to_string(),
                route_prefix: public_url.path().trim_end_matches('/').to_string(),
                max_bytes,
                tickets: Mutex::new(Tickets {
                    ttl,
                    entries: HashMap::new(),
                }),
            }),
        }
    }

    pub fn max_bytes(&self) -> u64 {
        self.inner.max_bytes
    }

    fn route_prefix(&self) -> &str {
        &self.inner.route_prefix
    }

    fn url_for(&self, ticket: &str) -> String {
        format!("{}/upload/{ticket}", self.inner.base_url)
    }

    fn tickets(&self) -> std::sync::MutexGuard<'_, Tickets> {
        self.inner
            .tickets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn ttl(&self) -> Duration {
        self.tickets().ttl
    }

    /// Consumes `ticket` for one upload attempt. The returned [`Attempt`]
    /// records an outcome no matter how the attempt ends.
    fn begin(&self, ticket: &str) -> Result<Attempt, BeginError> {
        let (key, owner, client, target) = self.tickets().begin(Instant::now(), ticket)?;
        Ok(Attempt {
            links: self.clone(),
            key,
            owner,
            client,
            target,
            writing: false,
            recorded: false,
        })
    }
}

/// One consumed ticket, on its way to an outcome. Dropping it without
/// recording one (the client hung up mid-upload, so the handler was
/// cancelled) records a failure, so `get_upload_status` never stays on
/// "uploading" forever.
struct Attempt {
    links: UploadLinks,
    key: String,
    owner: String,
    client: GrampsClient,
    target: UploadTarget,
    /// Set once requests that change the tree may have been sent.
    writing: bool,
    recorded: bool,
}

impl Attempt {
    fn record(&mut self, outcome: Phase) {
        self.recorded = true;
        self.links.tickets().finish(&self.key, outcome);
    }

    fn done(mut self, result: serde_json::Value) {
        self.record(Phase::Done(result));
    }

    fn failed(mut self, reason: String, handle: Option<Handle>) {
        self.record(Phase::Failed { reason, handle });
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if self.recorded {
            return;
        }
        let reason = if self.writing {
            "the server stopped handling this upload while writing to Gramps Web, so the media \
             may or may not have been written. Look for it (list_objects on media, newest \
             first) before uploading the file again with a new link."
        } else {
            "the upload was cut off before the whole file was received. Nothing was written. \
             Call create_upload_link again for a new link."
        };
        self.record(Phase::Failed {
            reason: reason.to_string(),
            handle: None,
        });
    }
}

/// Why `create_upload_link` or `get_upload_status` can't answer.
#[derive(Debug)]
pub enum LinkError {
    /// Gramps Web (or signing in to it) failed.
    Client(client::Error),
    /// The arguments ask for something a link can't do.
    Invalid(String),
    TooManyForUser,
    TooManyOverall,
    UnknownTicket,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::Client(e) => write!(f, "{e}"),
            LinkError::Invalid(msg) => write!(f, "{msg}. No upload link was created."),
            LinkError::TooManyForUser => write!(
                f,
                "you already hold {MAX_OPEN_PER_USER} upload links that are still waiting for \
                 their file, which is the limit. No new link was created. Upload to one of \
                 them, or wait for one to expire (a link lasts {} minutes), then call \
                 create_upload_link again.",
                TICKET_TTL.as_secs() / 60
            ),
            LinkError::TooManyOverall => write!(
                f,
                "this server already holds {MAX_OPEN_TOTAL} upload links that are still waiting \
                 for their file, which is its limit. No new link was created. Retry in a few \
                 minutes."
            ),
            LinkError::UnknownTicket => write!(
                f,
                "unknown ticket: this server holds no upload link with that ticket for you. \
                 Either it was never issued to you, or it is older than about an hour, or the \
                 server restarted since (tickets are kept in memory only). To find out whether \
                 a file arrived, look for the media with list_objects."
            ),
        }
    }
}

impl std::error::Error for LinkError {}

impl From<client::Error> for LinkError {
    fn from(e: client::Error) -> Self {
        LinkError::Client(e)
    }
}

/// Whether `handle` can stand as one path segment after `/api/media/`
/// without changing which resource the path names.
fn is_plain_handle(handle: &str) -> bool {
    !matches!(handle, "." | "..")
        && !handle
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "/\\?#%".contains(c))
}

/// `create_upload_link`: issues a ticket bound to `client`'s Gramps user and
/// returns the link, when it expires, the size limit and a curl command.
pub async fn create_link(
    links: &UploadLinks,
    client: GrampsClient,
    mut target: UploadTarget,
) -> Result<serde_json::Value, LinkError> {
    // Models fill optional arguments with "" as readily as they leave them out.
    target.replace_handle = target
        .replace_handle
        .map(|handle| handle.trim().to_string())
        .filter(|handle| !handle.is_empty());
    target.mime = target
        .mime
        .map(|mime| mime.trim().to_string())
        .filter(|mime| !mime.is_empty());
    if let Some(handle) = &target.replace_handle {
        // The handle becomes a path segment of the Gramps Web API: it must
        // name one media object and nothing else.
        if !is_plain_handle(handle) {
            return Err(LinkError::Invalid(format!(
                "replace_handle {handle:?} is not a media handle (a handle has no \"/\", \
                 \"?\", \"#\", \"%\" or white space, and is not \".\" or \"..\"). Pass the \
                 `handle` of the media object, as list_objects or get_object return it"
            )));
        }
        if target.description.is_some() || target.is_private.is_some() {
            return Err(LinkError::Invalid(
                "description and is_private cannot be combined with replace_handle: replacing \
                 a file keeps the record's own description and privacy (use update_media to \
                 change them)"
                    .to_string(),
            ));
        }
        // Fail now rather than after the client has sent the whole file.
        let keys = ["gramps_id".to_string()];
        get::get_object_by_handle(
            &client,
            "media",
            handle,
            get::ReadOptions {
                keys: Some(&keys),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| LinkError::Invalid(format!("replace_handle {handle}: {e}")))?;
    }

    let owner = client
        .user_id()
        .await
        .map_err(|e| LinkError::Invalid(format!("could not identify the Gramps user: {e}")))?;
    let ttl = links.ttl();
    let ticket = links
        .tickets()
        .issue(Instant::now(), &owner, client, target)
        .map_err(|e| match e {
            IssueError::TooManyForUser => LinkError::TooManyForUser,
            IssueError::TooManyOverall => LinkError::TooManyOverall,
        })?;

    let url = links.url_for(&ticket);
    let expires_at = chrono::Utc::now() + ttl;
    Ok(serde_json::json!({
        "url": url,
        "method": "PUT",
        "ticket": ticket,
        "expires_at": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "expires_in_seconds": ttl.as_secs(),
        "max_bytes": links.max_bytes(),
        "curl": format!("curl -sS -T /path/to/file '{url}'"),
    }))
}

/// `get_upload_status`: what became of a link, for the Gramps user that
/// asked for it. Accepts the bare ticket or the whole link.
pub async fn link_status(
    links: &UploadLinks,
    client: &GrampsClient,
    ticket: &str,
) -> Result<serde_json::Value, LinkError> {
    let owner = client.user_id().await?;
    let ticket = ticket.trim().rsplit('/').next().unwrap_or_default();
    let status = links
        .tickets()
        .status(Instant::now(), &owner, ticket)
        .ok_or(LinkError::UnknownTicket)?;
    Ok(match status {
        TicketStatus::Pending { expires_in } => serde_json::json!({
            "status": "pending",
            "expires_in_seconds": expires_in.as_secs(),
        }),
        TicketStatus::Uploading => serde_json::json!({ "status": "uploading" }),
        TicketStatus::Done(mut result) => {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("status".into(), "done".into());
            }
            result
        }
        TicketStatus::Failed { reason, handle } => {
            let mut body = serde_json::json!({ "status": "failed", "reason": reason });
            if let Some(handle) = handle {
                body["handle"] = handle.into();
            }
            body
        }
        TicketStatus::Expired => serde_json::json!({ "status": "expired" }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthManager;

    /// A client that is never asked to talk to anything: the ticket table only
    /// stores it.
    fn idle_client() -> GrampsClient {
        let api_url: Url = "http://gramps.invalid".parse().unwrap();
        let http = reqwest::Client::new();
        let auth = AuthManager::new(
            api_url.clone(),
            "unused".to_string(),
            "unused".to_string().into(),
            http.clone(),
        );
        GrampsClient::new(api_url, Arc::new(auth), 1024, http)
    }

    fn tickets() -> Tickets {
        Tickets {
            ttl: TICKET_TTL,
            entries: HashMap::new(),
        }
    }

    fn issue(table: &mut Tickets, now: Instant, owner: &str) -> String {
        table
            .issue(now, owner, idle_client(), UploadTarget::default())
            .expect("issuing under the limits should succeed")
    }

    #[test]
    fn ticket_is_256_random_bits_and_stored_only_as_its_hash() {
        let mut table = tickets();
        let now = Instant::now();
        let first = issue(&mut table, now, "user-a");
        let second = issue(&mut table, now, "user-a");

        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&first)
            .unwrap();
        assert_eq!(decoded.len(), 32);
        assert_ne!(first, second);
        assert!(!table.entries.contains_key(&first));
        assert!(table.entries.contains_key(&ticket_key(&first)));
    }

    #[test]
    fn begin_consumes_the_ticket_so_a_second_use_is_refused() {
        let mut table = tickets();
        let now = Instant::now();
        let ticket = issue(&mut table, now, "user-a");

        let (key, owner, _client, _target) = table.begin(now, &ticket).unwrap();
        assert_eq!(owner, "user-a");
        assert_eq!(
            table.status(now, "user-a", &ticket),
            Some(TicketStatus::Uploading)
        );
        assert_eq!(
            table.begin(now, &ticket).err(),
            Some(BeginError::AlreadyUsed)
        );

        table.finish(&key, Phase::Done(serde_json::json!({"handle": "h1"})));
        assert_eq!(
            table.begin(now, &ticket).err(),
            Some(BeginError::AlreadyUsed)
        );
        assert_eq!(
            table.status(now, "user-a", &ticket),
            Some(TicketStatus::Done(serde_json::json!({"handle": "h1"})))
        );
    }

    #[test]
    fn uploads_in_flight_are_limited_per_user_and_leave_the_ticket_usable() {
        let mut table = tickets();
        let now = Instant::now();
        let held: Vec<String> = (0..MAX_UPLOADING_PER_USER)
            .map(|_| {
                let ticket = issue(&mut table, now, "user-a");
                table.begin(now, &ticket).unwrap().0
            })
            .collect();

        let waiting = issue(&mut table, now, "user-a");
        assert_eq!(table.begin(now, &waiting).err(), Some(BeginError::Busy));
        assert!(matches!(
            table.status(now, "user-a", &waiting),
            Some(TicketStatus::Pending { .. })
        ));
        // Another user is not kept out by user-a's uploads.
        let other = issue(&mut table, now, "user-b");
        assert!(table.begin(now, &other).is_ok());

        // Once one of user-a's uploads is over, the very same ticket works.
        table.finish(
            &held[0],
            Phase::Failed {
                reason: "stalled".to_string(),
                handle: None,
            },
        );
        assert!(table.begin(now, &waiting).is_ok());
    }

    #[test]
    fn uploads_in_flight_are_limited_overall() {
        let mut table = tickets();
        let now = Instant::now();
        for n in 0..MAX_UPLOADING_TOTAL {
            let ticket = issue(&mut table, now, &format!("user-{n}"));
            table.begin(now, &ticket).unwrap();
        }
        let ticket = issue(&mut table, now, "user-late");
        assert_eq!(table.begin(now, &ticket).err(), Some(BeginError::Busy));
        // Refusals that say the ticket is no good still come first.
        assert_eq!(
            table.begin(now, "not-a-ticket").err(),
            Some(BeginError::Unknown)
        );
    }

    #[test]
    fn plain_handles_are_told_from_path_tricks() {
        for handle in ["a1b2c3d4e5f6", "_e5af0eb6dd14", "O-0001"] {
            assert!(is_plain_handle(handle), "{handle:?} should be accepted");
        }
        for handle in [
            ".",
            "..",
            "a/b",
            "../people",
            "a b",
            "a\tb",
            "a?keys=x",
            "a#b",
            "a%2Fb",
            "a\\b",
        ] {
            assert!(!is_plain_handle(handle), "{handle:?} should be refused");
        }
    }

    #[test]
    fn unknown_ticket_is_refused() {
        let mut table = tickets();
        let now = Instant::now();
        issue(&mut table, now, "user-a");
        assert_eq!(
            table.begin(now, "not-a-ticket").err(),
            Some(BeginError::Unknown)
        );
        assert_eq!(table.status(now, "user-a", "not-a-ticket"), None);
    }

    #[test]
    fn ticket_expires_after_its_ttl_and_stays_expired() {
        let mut table = tickets();
        let now = Instant::now();
        let ticket = issue(&mut table, now, "user-a");

        let just_before = now + TICKET_TTL - Duration::from_secs(1);
        assert_eq!(
            table.status(just_before, "user-a", &ticket),
            Some(TicketStatus::Pending {
                expires_in: Duration::from_secs(1)
            })
        );

        let after = now + TICKET_TTL;
        assert_eq!(table.begin(after, &ticket).err(), Some(BeginError::Expired));
        assert_eq!(
            table.status(after, "user-a", &ticket),
            Some(TicketStatus::Expired)
        );
        assert_eq!(table.begin(after, &ticket).err(), Some(BeginError::Expired));
    }

    #[test]
    fn outcome_is_forgotten_after_the_retention() {
        let mut table = tickets();
        let now = Instant::now();
        let ticket = issue(&mut table, now, "user-a");
        let (key, ..) = table.begin(now, &ticket).unwrap();
        table.finish(
            &key,
            Phase::Failed {
                reason: "too large".to_string(),
                handle: None,
            },
        );

        let kept = now + TICKET_TTL + RESULT_RETENTION - Duration::from_secs(1);
        assert!(matches!(
            table.status(kept, "user-a", &ticket),
            Some(TicketStatus::Failed { .. })
        ));
        let gone = now + TICKET_TTL + RESULT_RETENTION;
        assert_eq!(table.status(gone, "user-a", &ticket), None);
        assert!(table.entries.is_empty());
    }

    #[test]
    fn status_is_only_visible_to_the_user_who_asked_for_the_link() {
        let mut table = tickets();
        let now = Instant::now();
        let ticket = issue(&mut table, now, "user-a");
        assert!(table.status(now, "user-a", &ticket).is_some());
        assert_eq!(table.status(now, "user-b", &ticket), None);
    }

    #[test]
    fn open_links_are_limited_per_user() {
        let mut table = tickets();
        let now = Instant::now();
        let held: Vec<String> = (0..MAX_OPEN_PER_USER)
            .map(|_| issue(&mut table, now, "user-a"))
            .collect();
        assert_eq!(
            table
                .issue(now, "user-a", idle_client(), UploadTarget::default())
                .err(),
            Some(IssueError::TooManyForUser)
        );
        // Another user is not affected.
        issue(&mut table, now, "user-b");

        // An upload in progress still counts; a finished one frees the slot.
        let (key, ..) = table.begin(now, &held[0]).unwrap();
        assert_eq!(
            table
                .issue(now, "user-a", idle_client(), UploadTarget::default())
                .err(),
            Some(IssueError::TooManyForUser)
        );
        table.finish(&key, Phase::Done(serde_json::json!({})));
        issue(&mut table, now, "user-a");

        // So does expiry.
        let later = now + TICKET_TTL;
        issue(&mut table, later, "user-a");
    }

    #[test]
    fn open_links_are_limited_overall() {
        let mut table = tickets();
        let now = Instant::now();
        for n in 0..MAX_OPEN_TOTAL {
            issue(&mut table, now, &format!("user-{n}"));
        }
        assert_eq!(
            table
                .issue(now, "one-more-user", idle_client(), UploadTarget::default())
                .err(),
            Some(IssueError::TooManyOverall)
        );
    }

    #[test]
    fn finished_tickets_are_bounded_per_user_oldest_forgotten_first() {
        let mut table = tickets();
        let start = Instant::now();
        let mut issued = Vec::new();
        for n in 0..(MAX_ENTRIES_PER_USER + 5) {
            let now = start + Duration::from_millis(n as u64);
            let ticket = issue(&mut table, now, "user-a");
            let (key, ..) = table.begin(now, &ticket).unwrap();
            table.finish(&key, Phase::Done(serde_json::json!({ "n": n })));
            issued.push(ticket);
        }
        let now = start + Duration::from_secs(1);
        assert_eq!(table.entries.len(), MAX_ENTRIES_PER_USER);
        assert_eq!(table.status(now, "user-a", &issued[0]), None);
        assert!(table
            .status(now, "user-a", &issued[issued.len() - 1])
            .is_some());
    }

    #[test]
    fn dropping_an_attempt_without_an_outcome_records_a_failure() {
        let links = UploadLinks::new(&"https://mcp.example.com".parse().unwrap(), 1024);
        let ticket = links
            .tickets()
            .issue(
                Instant::now(),
                "user-a",
                idle_client(),
                UploadTarget::default(),
            )
            .unwrap();

        let attempt = links.begin(&ticket).unwrap();
        drop(attempt);

        let status = links.tickets().status(Instant::now(), "user-a", &ticket);
        match status {
            Some(TicketStatus::Failed { reason, handle }) => {
                assert!(reason.contains("Nothing was written"), "got: {reason}");
                assert_eq!(handle, None);
            }
            other => panic!("expected a recorded failure, got: {other:?}"),
        }
    }

    #[test]
    fn links_follow_the_public_url_including_its_path() {
        let root = UploadLinks::new(&"https://mcp.example.com".parse().unwrap(), 1);
        assert_eq!(root.route_prefix(), "");
        assert_eq!(root.url_for("T"), "https://mcp.example.com/upload/T");

        let nested = UploadLinks::new(&"https://gramps.example.com/mcp/".parse().unwrap(), 1);
        assert_eq!(nested.route_prefix(), "/mcp");
        assert_eq!(
            nested.url_for("T"),
            "https://gramps.example.com/mcp/upload/T"
        );
    }
}
