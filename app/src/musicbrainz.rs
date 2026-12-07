//! MusicBrainz Web Service v2 client (blocking) for disc lookup and metadata
//! correction.
//!
//! Targets the public `https://musicbrainz.org/ws/2` host by default. Local
//! mirrors (e.g. `musicbrainz-docker` running at `http://localhost:5000/ws/2`)
//! are supported via [`MusicBrainzClient::with_base_url`].
//!
//! ## Rate limiting and User-Agent
//!
//! Per the MusicBrainz Terms of Service the canonical host is throttled here
//! to one request per ~1.1 s and refuses to issue requests without a
//! configured `musicbrainz_user_agent`. Mirrors (non-canonical `base_url`)
//! bypass both: by convention they have no rate limit and no UA requirement.
//!
//! ## Retries
//!
//! A request that fails in a way that may pass (429, 502, 503, 504, a
//! timeout, a refused or dropped connection) is tried up to three times,
//! waiting 1 s then 2 s, or the server's `Retry-After` (capped at 10 s).
//! The public host answers 503 when rate-limited or busy; a self-hosted
//! mirror answers 503 for searches while its search service is down or
//! reindexing, and can time out on a cold cache. A 404 or other 4xx is
//! final. Exhausted retries are [`MbError::GaveUp`], naming the last error.
//!
//! ## OAuth
//!
//! All read endpoints (disc lookup, recording/release search, entity
//! lookups by MBID) are publicly accessible — no auth required. OAuth is
//! reserved for *write* operations (submitting disc IDs back, edits,
//! ratings, collections). [`MusicBrainzClient::with_auth_token`] exists as
//! a forward-compatible hook; when set the token is sent as a
//! `Bearer` header so a future submission feature can reuse the same
//! client without restructuring.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Default public MusicBrainz Web Service v2 base URL.
pub const DEFAULT_BASE_URL: &str = "https://musicbrainz.org/ws/2";

/// Errors surfaced by the MusicBrainz client.
#[derive(Debug)]
pub enum MbError {
    /// Transport-level failure (DNS, TCP, TLS, IO).
    Transport(String),
    /// Server returned a non-2xx, non-404 status.
    Http { status: u16, body: String },
    /// JSON deserialization failed.
    Decode(String),
    /// No `musicbrainz_user_agent` configured while targeting the canonical host.
    MissingUserAgent,
    /// Resource (disc, recording, release) not found.
    NotFound,
    /// Every attempt at a request failed in a way that could have been
    /// transient (a 429/502/503/504, a timeout, a refused or dropped
    /// connection); `last` is the final attempt's error.
    GaveUp { attempts: u32, last: Box<MbError> },
}

impl std::fmt::Display for MbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MbError::Transport(s) => write!(f, "transport error: {s}"),
            MbError::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            MbError::Decode(s) => write!(f, "decode error: {s}"),
            MbError::MissingUserAgent => write!(
                f,
                "musicbrainz_user_agent must be set in config to query the public MusicBrainz host"
            ),
            MbError::NotFound => write!(f, "not found in MusicBrainz"),
            MbError::GaveUp { attempts, last } => {
                write!(f, "{last} (gave up after {attempts} attempts)")
            }
        }
    }
}

impl std::error::Error for MbError {}

/// Blocking MusicBrainz client. Cheap to construct, safe to share across
/// threads (rate-limit state is internally synchronised).
pub struct MusicBrainzClient {
    base_url: String,
    user_agent: Option<String>,
    auth_token: Option<String>,
    last_call: Mutex<Option<Instant>>,
    retry: RetryPolicy,
}

/// How a request that failed in a way that may pass is retried: a 429,
/// 502, 503 or 504, a timeout, a refused or dropped connection. The
/// public host answers 503 when rate-limited or busy, and a self-hosted
/// mirror answers 503 for searches while its search service is down or
/// reindexing, and can be slow on a cold cache.
#[derive(Debug, Clone, Copy)]
struct RetryPolicy {
    /// Tries in all, the first included.
    attempts: u32,
    /// Wait before the first retry; doubles for each one after.
    backoff: Duration,
    /// Cap on any wait, a server's `Retry-After` included.
    max_wait: Duration,
}

const DEFAULT_RETRY: RetryPolicy = RetryPolicy {
    attempts: 3,
    backoff: Duration::from_secs(1),
    max_wait: Duration::from_secs(10),
};

/// What one attempt at a request produced.
enum Attempt {
    Body(String),
    /// Failed in a way that may pass; `after` is the server's
    /// `Retry-After`, when it sent one.
    Retry {
        error: MbError,
        after: Option<Duration>,
    },
    /// Failed in a way retrying cannot fix (404, 400, a bad URL).
    Fail(MbError),
}

/// Run `attempt` until it produces a body, fails for good, or runs out of
/// tries, sleeping (through `sleep`) between tries.
fn with_retries(
    policy: RetryPolicy,
    mut attempt: impl FnMut() -> Attempt,
    mut sleep: impl FnMut(Duration),
) -> Result<String, MbError> {
    let mut tries = 0;
    loop {
        tries += 1;
        match attempt() {
            Attempt::Body(body) => return Ok(body),
            Attempt::Fail(error) => return Err(error),
            Attempt::Retry { error, after } => {
                if tries >= policy.attempts {
                    return Err(if tries > 1 {
                        MbError::GaveUp {
                            attempts: tries,
                            last: Box::new(error),
                        }
                    } else {
                        error
                    });
                }
                let backoff = policy.backoff.saturating_mul(1 << (tries - 1));
                sleep(after.unwrap_or(backoff).min(policy.max_wait));
            }
        }
    }
}

/// A `Retry-After` given in seconds. The HTTP-date form is ignored (the
/// backoff applies instead).
fn retry_after(resp: &ureq::Response) -> Option<Duration> {
    resp.header("Retry-After")?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// Sort one request's outcome into a body, a retry, or a final failure.
fn classify(result: Result<ureq::Response, ureq::Error>) -> Attempt {
    match result {
        Ok(resp) => match resp.into_string() {
            Ok(body) => Attempt::Body(body),
            // The connection dropped mid-body.
            Err(e) => Attempt::Retry {
                error: MbError::Transport(format!("reading the response: {e}")),
                after: None,
            },
        },
        Err(ureq::Error::Status(404, _)) => Attempt::Fail(MbError::NotFound),
        Err(ureq::Error::Status(status, resp)) => {
            let after = retry_after(&resp);
            let error = MbError::Http {
                status,
                body: resp.into_string().unwrap_or_default(),
            };
            if matches!(status, 429 | 502 | 503 | 504) {
                Attempt::Retry { error, after }
            } else {
                Attempt::Fail(error)
            }
        }
        Err(ureq::Error::Transport(t)) => {
            use ureq::ErrorKind::*;
            let config_error = matches!(
                t.kind(),
                InvalidUrl
                    | UnknownScheme
                    | InsecureRequestHttpsOnly
                    | TooManyRedirects
                    | InvalidProxyUrl
                    | ProxyUnauthorized
            );
            let error = MbError::Transport(t.to_string());
            if config_error {
                Attempt::Fail(error)
            } else {
                // Timeouts, refused or reset connections, DNS hiccups.
                Attempt::Retry { error, after: None }
            }
        }
    }
}

impl MusicBrainzClient {
    /// New client targeting [`DEFAULT_BASE_URL`].
    pub fn new(user_agent: Option<String>) -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            user_agent,
            auth_token: None,
            last_call: Mutex::new(None),
            retry: DEFAULT_RETRY,
        }
    }

    /// Override the base URL. Use this for locally hosted MusicBrainz mirrors.
    /// Strips a trailing `/` so callers can pass either form.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        let mut url = base_url.into();
        while url.ends_with('/') {
            url.pop();
        }
        self.base_url = url;
        self
    }

    /// Retry without waiting, for tests that drive a local server.
    #[cfg(test)]
    fn with_instant_retries(mut self) -> Self {
        self.retry.backoff = Duration::ZERO;
        self.retry.max_wait = Duration::ZERO;
        self
    }

    /// Reserved for future OAuth or personal-token support.
    pub fn with_auth_token(mut self, token: impl Into<String>) -> Self {
        self.auth_token = Some(token.into());
        self
    }

    /// True when targeting the public musicbrainz.org host; this gates both
    /// the rate limiter and the strict UA requirement.
    ///
    /// Matches the literal host (with optional `:port`) — `musicbrainz.org`
    /// only, not subdomains and not look-alikes like
    /// `musicbrainz.org.evil.example`. A misclassified URL would trip into
    /// the *stricter* path (rate-limited, UA required) so the worst-case is
    /// degraded performance, not a bypass; tightening still avoids surprising
    /// the user.
    fn is_canonical_host(&self) -> bool {
        let lowered = self.base_url.to_ascii_lowercase();
        for scheme in ["https://", "http://"] {
            let Some(rest) = lowered.strip_prefix(scheme) else {
                continue;
            };
            let host = match rest.find(['/', ':']) {
                Some(end) => &rest[..end],
                None => rest,
            };
            if host == "musicbrainz.org" {
                return true;
            }
        }
        false
    }

    fn throttle(&self) {
        if !self.is_canonical_host() {
            return;
        }
        let mut last = self
            .last_call
            .lock()
            .expect("musicbrainz throttle mutex poisoned");
        let min_interval = Duration::from_millis(1100);
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < min_interval {
                std::thread::sleep(min_interval - elapsed);
            }
        }
        *last = Some(Instant::now());
    }

    fn resolve_user_agent(&self) -> Result<String, MbError> {
        match self
            .user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ua) => Ok(ua.to_string()),
            None if self.is_canonical_host() => Err(MbError::MissingUserAgent),
            None => Ok(format!(
                "zytunes/{} (local-mirror)",
                env!("CARGO_PKG_VERSION")
            )),
        }
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, url: &str) -> Result<T, MbError> {
        // 10s timeout per attempt — a hung MB host (or a wedged local
        // mirror) must not block the background worker indefinitely. The
        // worker thread is shared with CD detection, so an indefinite hang
        // halts all subsequent `DetectCd` commands until the user restarts
        // the TUI. With retries the worst case is three attempts plus the
        // waits between them: ~33 s.
        const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

        let ua = self.resolve_user_agent()?;
        let body = with_retries(
            self.retry,
            || {
                // Every attempt counts against the public host's rate
                // limit, retries included.
                self.throttle();
                let mut req = ureq::get(url)
                    .timeout(REQUEST_TIMEOUT)
                    .set("User-Agent", &ua)
                    .set("Accept", "application/json");
                if let Some(token) = &self.auth_token {
                    req = req.set("Authorization", &format!("Bearer {token}"));
                }
                classify(req.call())
            },
            std::thread::sleep,
        )?;
        parse_json(&body)
    }

    /// Look up a disc by its MusicBrainz disc ID.
    ///
    /// Includes recordings, artist credits, release groups, ISRCs and label
    /// info in a single round trip so the import overlay can render full
    /// track listings and the rip pipeline can write Picard-equivalent tags
    /// without follow-up calls. The `isrcs` inc lands per-recording; `labels`
    /// adds `label-info[*].catalog-number` + `label-info[*].label.name` at
    /// the release level.
    pub fn lookup_disc(&self, mb_disc_id: &str) -> Result<DiscLookupResponse, MbError> {
        let url = format!(
            "{}/discid/{}?inc=recordings+artist-credits+release-groups+isrcs+labels+genres&fmt=json",
            self.base_url,
            url_encode(mb_disc_id),
        );
        self.get_json(&url)
    }

    /// Search MB releases by artist + album.
    ///
    /// Builds a Lucene query of the form `release:"<album>" AND artist:"<artist>"`
    /// with the special characters that the Lucene parser treats as operators
    /// escaped (so `AC/DC` doesn't blow up). Returns up to `limit` hits ranked
    /// by MB's relevance score.
    ///
    /// Soundtracks are credited to Various Artists, not the per-track feat.
    /// artist (`Jim Sturgess feat. T.V. Carpio` on *Across the Universe*).
    /// When the first query returns no hits and the album title is non-empty,
    /// a second query retries with artist `Various Artists`.
    ///
    /// `on_retry` is called with the retry's URL just before it is sent,
    /// and not at all when the first query is the answer, so a caller can
    /// log the fallback without owning a second copy of the rule.
    pub fn search_releases(
        &self,
        artist: &str,
        album: &str,
        limit: u32,
        on_retry: impl FnOnce(&str),
    ) -> Result<ReleaseSearchResponse, MbError> {
        search_with_various_artists_fallback(
            artist,
            album,
            |artist| self.get_json(&self.search_releases_url(artist, album, limit)),
            || on_retry(&self.search_releases_url(VARIOUS_ARTISTS, album, limit)),
        )
    }

    /// The URL that [`Self::search_releases`] would request. Exposed so callers
    /// can log it for diagnostics without having to reconstruct it
    /// themselves (and risk drifting out of sync with the real impl).
    pub fn search_releases_url(&self, artist: &str, album: &str, limit: u32) -> String {
        // Defensive trim: callers should already pass clean values (dirlib
        // normalises identity tags at scan time), but a stale cache or a
        // future caller writing through this path could still hand us
        // "311                           " and get zero Solr hits. Trim
        // belt-and-suspenders style.
        let artist = artist.trim();
        let album = album.trim();
        // A blank field is left out: an empty phrase matches nothing.
        let query = [("release", album), ("artist", artist)]
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(field, v)| format!("{field}:\"{}\"", lucene_escape(v)))
            .collect::<Vec<_>>()
            .join(" AND ");
        format!(
            "{}/release/?query={}&limit={}&fmt=json",
            self.base_url,
            url_encode(&query),
            limit,
        )
    }

    /// Full release lookup by MBID.
    ///
    /// Includes the same `inc` set as `lookup_disc` so callers get track
    /// listings, artist credits, release groups, per-recording ISRCs, and
    /// label info in one round trip, plus `discids`: a release found by
    /// search names the disc IDs on each medium, so the CD view can tell
    /// which disc of a set is in the drive ([`Release::medium_for_disc`]).
    pub fn lookup_release_full(&self, mbid: &str) -> Result<Release, MbError> {
        self.get_json(&self.lookup_release_url(mbid))
    }

    /// The URL [`Self::lookup_release_full`] requests.
    pub fn lookup_release_url(&self, mbid: &str) -> String {
        format!(
            "{}/release/{}?inc=recordings+artist-credits+release-groups+isrcs+labels+genres+discids&fmt=json",
            self.base_url,
            url_encode(mbid),
        )
    }

    /// Look up a recording by MBID, including the releases it appears on
    /// (`inc=releases+artist-credits`). Used as a fallback for AcoustID
    /// hits where the recording matched but the AcoustID response's
    /// `recordings[].releases[]` list was empty — MB itself usually knows
    /// the recording→release links the AcoustID submission didn't include.
    pub fn lookup_recording_with_releases(
        &self,
        mbid: &str,
    ) -> Result<RecordingLookupResponse, MbError> {
        let url = format!(
            "{}/recording/{}?inc=releases+artist-credits&fmt=json",
            self.base_url,
            url_encode(mbid),
        );
        self.get_json(&url)
    }
}

const VARIOUS_ARTISTS: &str = "Various Artists";

/// The Various Artists fallback, with the HTTP call abstracted to `query`
/// (given the artist to search under) so the rule is testable offline and
/// exists exactly once.
fn search_with_various_artists_fallback<E>(
    artist: &str,
    album: &str,
    mut query: impl FnMut(&str) -> Result<ReleaseSearchResponse, E>,
    on_retry: impl FnOnce(),
) -> Result<ReleaseSearchResponse, E> {
    let first = query(artist)?;
    if first.releases.is_empty() && should_retry_various_artists(artist, album) {
        on_retry();
        query(VARIOUS_ARTISTS)
    } else {
        Ok(first)
    }
}

/// Soundtrack releases are filed under Various Artists. Retry that artist
/// when `artist`+`album` produced no Solr hits — not when the album title is
/// blank (that query would match every VA release) or the artist is already VA.
fn should_retry_various_artists(artist: &str, album: &str) -> bool {
    !album.trim().is_empty() && !is_various_artists(artist)
}

fn is_various_artists(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "various artists" | "various"
    )
}

/// Escape a string for use inside a Lucene quoted phrase. We always wrap the
/// user value in double quotes in the query, so only the two characters that
/// terminate or escape inside a quoted phrase need escaping: `"` and `\`.
fn lucene_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn parse_json<T: for<'de> Deserialize<'de>>(body: &str) -> Result<T, MbError> {
    serde_json::from_str(body).map_err(|e| {
        // Include a body excerpt so callers debugging a malformed mirror
        // response don't have to re-issue the request to see what came back.
        let excerpt = body_excerpt(body);
        MbError::Decode(format!("{e} (body excerpt: {excerpt:?})"))
    })
}

/// Trim a JSON body to a short single-line excerpt suitable for an error.
fn body_excerpt(body: &str) -> String {
    const LIMIT: usize = 120;
    let mut chars: String = body
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(LIMIT)
        .collect();
    if body.chars().count() > LIMIT {
        chars.push('…');
    }
    chars
}

/// Percent-encode the small set of characters that can appear in MusicBrainz
/// IDs and path segments. Disc IDs are URL-safe base64 with `-`, `.`, `_`
/// substitutions — only the `+` from older encodings would need escaping, and
/// our disc-id calculator already substitutes that, but encode defensively in
/// case callers pass in raw input from elsewhere.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// -------------------- Response types --------------------

/// Top-level disc lookup response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DiscLookupResponse {
    pub id: String,
    #[serde(default)]
    pub releases: Vec<Release>,
}

/// Top-level release-search response (`/release/?query=...`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReleaseSearchResponse {
    #[serde(default)]
    pub releases: Vec<ReleaseSearchHit>,
}

/// A single hit in `ReleaseSearchResponse::releases`. The search endpoint
/// returns a leaner shape than the full release lookup (no `media[*].tracks`),
/// so this is a distinct struct rather than reusing [`Release`].
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReleaseSearchHit {
    pub id: String,
    /// MB relevance score (0-100). Higher = better match.
    #[serde(default)]
    pub score: u32,
    pub title: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default, rename = "artist-credit")]
    pub artist_credit: Vec<ArtistCredit>,
    #[serde(default, rename = "release-group")]
    pub release_group: Option<ReleaseGroup>,
    /// Per-medium metadata WITHOUT track listings. The search endpoint surfaces
    /// `track-count` here but not the full `tracks` array.
    #[serde(default)]
    pub media: Vec<MediumSummary>,
    /// Aggregate track count across all media — present on hits where MB has
    /// computed it. Display falls back to summing `media[*].track_count`.
    #[serde(default, rename = "track-count")]
    pub track_count: Option<u32>,
    #[serde(default, rename = "label-info")]
    pub label_info: Vec<LabelInfo>,
}

/// Search-endpoint medium shape: just position/format/track-count. The full
/// release lookup uses [`Medium`] which carries `tracks: Vec<Track>`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MediumSummary {
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default, rename = "track-count")]
    pub track_count: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Release {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default, rename = "artist-credit")]
    pub artist_credit: Vec<ArtistCredit>,
    #[serde(default)]
    pub media: Vec<Medium>,
    #[serde(default, rename = "release-group")]
    pub release_group: Option<ReleaseGroup>,
    /// Bar/UPC. MB returns empty string when unknown (not null), so the
    /// rip-time `set_string` early-return on empty values handles that.
    #[serde(default)]
    pub barcode: Option<String>,
    /// Amazon ASIN. Sometimes `null`, sometimes absent — `Option` either way.
    #[serde(default)]
    pub asin: Option<String>,
    /// MB release status: "Official", "Promotion", "Bootleg", "Pseudo-Release".
    #[serde(default)]
    pub status: Option<String>,
    /// Physical packaging: "Jewel Case", "Digipak", "Gatefold Cover", etc.
    #[serde(default)]
    pub packaging: Option<String>,
    #[serde(default, rename = "text-representation")]
    pub text_representation: Option<TextRepresentation>,
    /// Label + catalog-number pairs (requires `inc=labels`). May be empty
    /// for self-releases or labelless promo discs.
    #[serde(default, rename = "label-info")]
    pub label_info: Vec<LabelInfo>,
    /// Release-level genres (requires `inc=genres`). Usually empty —
    /// release-group genres are the populated source. Kept as a fallback
    /// for the rare case where only the release carries genre votes.
    #[serde(default)]
    pub genres: Vec<MbGenre>,
}

/// Language + script the release's text is in (ISO 639-3 / ISO 15924).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TextRepresentation {
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub script: Option<String>,
}

/// One label / catalog-number pairing for a release.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LabelInfo {
    #[serde(default, rename = "catalog-number")]
    pub catalog_number: Option<String>,
    #[serde(default)]
    pub label: Option<Label>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Label {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ArtistCredit {
    pub name: String,
    #[serde(default)]
    pub joinphrase: Option<String>,
    #[serde(default)]
    pub artist: Option<Artist>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Artist {
    pub id: String,
    pub name: String,
    #[serde(default, rename = "sort-name")]
    pub sort_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Medium {
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default, rename = "track-count")]
    pub track_count: Option<u32>,
    /// Disc IDs MusicBrainz has for this medium. A `/discid` lookup always
    /// lists them; a release lookup does with `inc=discids`.
    #[serde(default)]
    pub discs: Vec<MbDisc>,
    #[serde(default)]
    pub tracks: Vec<Track>,
}

/// One disc ID attached to a [`Medium`].
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MbDisc {
    pub id: String,
}

impl Release {
    /// Index into `media` of the medium that is the CD in the drive.
    ///
    /// A disc lookup answers with the whole release, every disc of a set
    /// included, so taking the first medium put disc 1's tracks on disc 2.
    /// In order of trust:
    ///
    /// 1. the medium MusicBrainz lists `disc_id` under;
    /// 2. the only medium with `toc_tracks` tracks (a release found by
    ///    search, where the disc's ID was never submitted);
    /// 3. the first medium with tracks.
    ///
    /// A medium without a track listing (a DVD in a CD+DVD set) is never
    /// picked. `None` when no medium has tracks.
    pub fn medium_for_disc(&self, disc_id: &str, toc_tracks: usize) -> Option<usize> {
        let audio = || {
            self.media
                .iter()
                .enumerate()
                .filter(|(_, m)| !m.tracks.is_empty())
        };
        if let Some((i, _)) = audio().find(|(_, m)| m.discs.iter().any(|d| d.id == disc_id)) {
            return Some(i);
        }
        let mut same_count = audio().filter(|(_, m)| m.tracks.len() == toc_tracks);
        if let (Some((i, _)), None) = (same_count.next(), same_count.next()) {
            return Some(i);
        }
        audio().next().map(|(i, _)| i)
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Track {
    pub id: String,
    pub number: String,
    #[serde(default)]
    pub position: Option<u32>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub length: Option<u32>,
    #[serde(default)]
    pub recording: Option<Recording>,
    #[serde(default, rename = "artist-credit")]
    pub artist_credit: Vec<ArtistCredit>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Recording {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub length: Option<u32>,
    #[serde(default, rename = "artist-credit")]
    pub artist_credit: Vec<ArtistCredit>,
    /// Phonographic ISRCs. MB stores them on the recording (the canonical
    /// location) — `track.isrcs` is not populated in practice on disc lookup.
    #[serde(default)]
    pub isrcs: Vec<String>,
}

/// Top-level shape of `/recording/{mbid}?inc=releases+artist-credits`.
/// Matches the search-hit shape closely so the tag-manager can convert
/// the contained releases into the same `ReleaseSearchHit` rows as the
/// AcoustID and MB-search paths.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RecordingLookupResponse {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, rename = "artist-credit")]
    pub artist_credit: Vec<ArtistCredit>,
    /// Releases this recording appears on. Each release here carries the
    /// lighter "search hit" shape (no `media[*].tracks`), so the
    /// tag-manager round-trips through `lookup_release_full` for the
    /// user-picked one.
    #[serde(default)]
    pub releases: Vec<RecordingReleaseRef>,
}

/// Release entry inside a `RecordingLookupResponse`. Strictly less data
/// than a full `Release` — the recording-lookup endpoint omits `media[*]`
/// and `artist-credit` at the release level even with `inc=artist-credits`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RecordingReleaseRef {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, rename = "release-group")]
    pub release_group: Option<ReleaseGroup>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReleaseGroup {
    pub id: String,
    pub title: String,
    #[serde(default, rename = "primary-type")]
    pub primary_type: Option<String>,
    #[serde(default, rename = "first-release-date")]
    pub first_release_date: Option<String>,
    /// Crowd-curated genres for the release group (requires `inc=genres`).
    /// Ranked by `count` — the most-voted genre is generally what Picard
    /// would write. Picard prefers release-group genres over release-level
    /// because they aggregate across all releases in the group.
    #[serde(default)]
    pub genres: Vec<MbGenre>,
}

/// One MB genre. Score by `count` (number of users who tagged the entity
/// with this genre) when picking a single representative.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MbGenre {
    pub name: String,
    #[serde(default)]
    pub count: u32,
}

/// Join an artist-credit list into a single display string honouring `joinphrase`.
pub fn render_artist_credit(credits: &[ArtistCredit]) -> String {
    let mut out = String::new();
    for ac in credits {
        out.push_str(&ac.name);
        if let Some(jp) = &ac.joinphrase {
            out.push_str(jp);
        }
    }
    out
}

/// Album-artist for tags and `{AlbumArtist}/{Album}` folders.
///
/// Featuring joins stay on the *track* artist: the credit is cut at the
/// first featuring join phrase. `2Pac feat. The Notorious B.I.G.` files
/// under `2Pac`, and `A & B feat. C` under `A & B`. Collaborations joined
/// with `&` / `and` / `,` keep the full credit.
pub fn canonical_album_artist(credits: &[ArtistCredit]) -> String {
    let kept = match credits.iter().position(has_featuring_join) {
        // No featuring join: the whole credit is the album artist.
        None => credits,
        // Keep every credit up to and including the one whose join phrase
        // introduces the guest (`A feat. B` → `A`, `A & B feat. C` → `A & B`).
        Some(feat_at) => &credits[..=feat_at],
    };
    join_entity_names(kept)
}

/// Join credits on each artist entity's own name, not the per-release
/// "credited as" spelling, so one artist does not land in two folders.
/// See [`primary_credit_name`]: this changes rip folders and the
/// ALBUMARTIST tag for any release credited under an alias.
fn join_entity_names(credits: &[ArtistCredit]) -> String {
    let mut out = String::new();
    for (i, ac) in credits.iter().enumerate() {
        out.push_str(primary_credit_name(ac));
        if i + 1 < credits.len() {
            if let Some(jp) = &ac.joinphrase {
                out.push_str(jp);
            }
        }
    }
    out.trim().to_string()
}

/// The artist's MusicBrainz primary name (`artist.name`), falling back to
/// the release's credited-as name (`name`) only when the entity is absent
/// or blank. A release credited to "alice in chains" therefore files and
/// tags as "Alice In Chains" — the album artist follows the entity, not
/// how this particular release spelled it.
fn primary_credit_name(ac: &ArtistCredit) -> &str {
    ac.artist
        .as_ref()
        .map(|a| a.name.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ac.name.trim())
}

/// This credit's join phrase introduces a featured guest: one of its
/// words is `feat`, `featuring`, or `ft` (with or without a trailing
/// period, any case). Whole words only, so a phrase merely containing
/// those letters (`" after "`, `" defeats "`) stays a collaboration.
fn has_featuring_join(credit: &ArtistCredit) -> bool {
    credit.joinphrase.as_deref().is_some_and(|j| {
        j.split(|c: char| !c.is_alphanumeric()).any(|w| {
            ["feat", "featuring", "ft"]
                .iter()
                .any(|k| w.eq_ignore_ascii_case(k))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- Retries --

    const QUICK: RetryPolicy = RetryPolicy {
        attempts: 3,
        backoff: Duration::from_secs(1),
        max_wait: Duration::from_secs(10),
    };

    fn http(status: u16) -> MbError {
        MbError::Http {
            status,
            body: String::new(),
        }
    }

    /// Run `with_retries` over scripted attempts; returns the result and
    /// the waits it asked for.
    fn run(mut script: Vec<Attempt>) -> (Result<String, MbError>, Vec<Duration>) {
        script.reverse();
        let mut waits = Vec::new();
        let result = with_retries(
            QUICK,
            || script.pop().expect("an attempt"),
            |d| waits.push(d),
        );
        (result, waits)
    }

    #[test]
    fn a_busy_server_is_retried_until_it_answers() {
        let (result, waits) = run(vec![
            Attempt::Retry {
                error: http(503),
                after: None,
            },
            Attempt::Body("ok".into()),
        ]);
        assert_eq!(result.unwrap(), "ok");
        assert_eq!(waits, [Duration::from_secs(1)]);
    }

    #[test]
    fn retries_back_off_then_give_up_naming_the_last_error() {
        let (result, waits) = run(vec![
            Attempt::Retry {
                error: http(503),
                after: None,
            },
            Attempt::Retry {
                error: MbError::Transport("timed out".into()),
                after: None,
            },
            Attempt::Retry {
                error: http(502),
                after: None,
            },
        ]);
        assert_eq!(waits, [Duration::from_secs(1), Duration::from_secs(2)]);
        let err = result.unwrap_err();
        assert!(
            matches!(&err, MbError::GaveUp { attempts: 3, last } if matches!(**last, MbError::Http { status: 502, .. })),
            "{err:?}"
        );
        assert_eq!(err.to_string(), "HTTP 502:  (gave up after 3 attempts)");
    }

    #[test]
    fn retry_after_is_honoured_up_to_the_cap() {
        let (_, waits) = run(vec![
            Attempt::Retry {
                error: http(503),
                after: Some(Duration::from_secs(4)),
            },
            Attempt::Retry {
                error: http(503),
                after: Some(Duration::from_secs(120)),
            },
            Attempt::Body("ok".into()),
        ]);
        assert_eq!(waits, [Duration::from_secs(4), Duration::from_secs(10)]);
    }

    #[test]
    fn a_final_failure_is_not_retried() {
        let (result, waits) = run(vec![Attempt::Fail(MbError::NotFound)]);
        assert!(matches!(result, Err(MbError::NotFound)));
        assert!(waits.is_empty());
    }

    fn response(raw: &str) -> ureq::Response {
        raw.parse().expect("a raw HTTP response")
    }

    #[test]
    fn classify_retries_busy_statuses_and_fails_the_rest() {
        let busy = response("HTTP/1.1 503 Service Unavailable\r\nRetry-After: 3\r\n\r\nbusy");
        match classify(Err(ureq::Error::Status(503, busy))) {
            Attempt::Retry { error, after } => {
                assert!(matches!(error, MbError::Http { status: 503, .. }));
                assert_eq!(after, Some(Duration::from_secs(3)));
            }
            _ => panic!("503 is retried"),
        }
        let bad = response("HTTP/1.1 400 Bad Request\r\n\r\nbad query");
        assert!(matches!(
            classify(Err(ureq::Error::Status(400, bad))),
            Attempt::Fail(MbError::Http { status: 400, .. })
        ));
        let missing = response("HTTP/1.1 404 Not Found\r\n\r\n");
        assert!(matches!(
            classify(Err(ureq::Error::Status(404, missing))),
            Attempt::Fail(MbError::NotFound)
        ));
    }

    /// A one-request-per-connection HTTP server on localhost answering
    /// with `statuses` in turn (200 carries a disc lookup body).
    fn serve(statuses: Vec<u16>) -> (String, std::thread::JoinHandle<usize>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/ws/2", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut served = 0;
            for status in statuses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = if status == 200 {
                    r#"{"id":"d1","releases":[]}"#
                } else {
                    "busy"
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                served += 1;
            }
            served
        });
        (base, handle)
    }

    #[test]
    fn a_mirror_answering_503_then_200_is_retried_end_to_end() {
        let (base, server) = serve(vec![503, 503, 200]);
        let client = MusicBrainzClient::new(None)
            .with_base_url(base)
            .with_instant_retries();
        let resp = client.lookup_disc("d1").expect("third attempt answers");
        assert_eq!(resp.id, "d1");
        assert_eq!(server.join().unwrap(), 3);
    }

    #[test]
    fn a_mirror_that_stays_busy_gives_up_after_three_attempts() {
        let (base, server) = serve(vec![503, 503, 503]);
        let client = MusicBrainzClient::new(None)
            .with_base_url(base)
            .with_instant_retries();
        let err = client.lookup_disc("d1").unwrap_err();
        assert!(
            matches!(err, MbError::GaveUp { attempts: 3, .. }),
            "{err:?}"
        );
        assert_eq!(server.join().unwrap(), 3);
    }

    #[test]
    fn a_mirror_that_is_down_is_retried_then_reported() {
        // Bind, then free a port so nothing listens on it.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let client = MusicBrainzClient::new(None)
            .with_base_url(format!("http://127.0.0.1:{port}/ws/2"))
            .with_instant_retries();
        let err = client.lookup_disc("d1").unwrap_err();
        assert!(
            matches!(&err, MbError::GaveUp { attempts: 3, last } if matches!(**last, MbError::Transport(_))),
            "{err:?}"
        );
    }

    #[test]
    fn a_missing_disc_is_not_retried() {
        let (base, server) = serve(vec![404]);
        let client = MusicBrainzClient::new(None)
            .with_base_url(base)
            .with_instant_retries();
        assert!(matches!(client.lookup_disc("d1"), Err(MbError::NotFound)));
        assert_eq!(server.join().unwrap(), 1, "one request only");
    }

    #[test]
    fn canonical_host_detection() {
        let c = MusicBrainzClient::new(Some("ua".into()));
        assert!(c.is_canonical_host());

        let c =
            MusicBrainzClient::new(Some("ua".into())).with_base_url("http://localhost:5000/ws/2");
        assert!(!c.is_canonical_host());

        let c =
            MusicBrainzClient::new(Some("ua".into())).with_base_url("https://mb.example.org/ws/2");
        assert!(!c.is_canonical_host());
    }

    #[test]
    fn canonical_host_rejects_subdomain_lookalikes() {
        for url in [
            "https://musicbrainz.org.evil.example/ws/2",
            "https://musicbrainz.orgfoo/ws/2",
            "https://api.musicbrainz.org/ws/2",
            "https://musicbrainzborg/ws/2",
        ] {
            let c = MusicBrainzClient::new(Some("ua".into())).with_base_url(url);
            assert!(!c.is_canonical_host(), "should reject: {url}");
        }
    }

    #[test]
    fn canonical_host_accepts_port_and_no_path() {
        for url in [
            "https://musicbrainz.org",
            "https://musicbrainz.org:443/ws/2",
            "http://musicbrainz.org/ws/2",
        ] {
            let c = MusicBrainzClient::new(Some("ua".into())).with_base_url(url);
            assert!(c.is_canonical_host(), "should accept: {url}");
        }
    }

    #[test]
    fn body_excerpt_truncates_and_strips_control_chars() {
        let short = "{\"id\":\"abc\"}";
        assert_eq!(body_excerpt(short), short);

        let with_ctrl = "line1\nline2\tend";
        assert_eq!(body_excerpt(with_ctrl), "line1 line2 end");

        let long = "a".repeat(200);
        let excerpt = body_excerpt(&long);
        assert_eq!(excerpt.chars().count(), 121); // 120 chars + ellipsis
        assert!(excerpt.ends_with('…'));
    }

    #[test]
    fn decode_error_includes_body_excerpt() {
        let err = parse_json::<DiscLookupResponse>("not json at all { broken").unwrap_err();
        let s = format!("{err}");
        assert!(s.contains("body excerpt"), "missing excerpt in: {s}");
        assert!(s.contains("not json"), "missing body text in: {s}");
    }

    #[test]
    fn mirror_fallback_ua_carries_crate_version() {
        let c = MusicBrainzClient::new(None).with_base_url("http://localhost:5000/ws/2");
        let ua = c.resolve_user_agent().unwrap();
        assert!(ua.contains(env!("CARGO_PKG_VERSION")));
        assert!(ua.contains("local-mirror"));
    }

    #[test]
    fn base_url_trailing_slash_stripped() {
        let c = MusicBrainzClient::new(Some("ua".into()))
            .with_base_url("http://localhost:5000/ws/2///");
        assert_eq!(c.base_url, "http://localhost:5000/ws/2");
    }

    #[test]
    fn missing_user_agent_blocks_canonical_host() {
        let c = MusicBrainzClient::new(None);
        let err = c.resolve_user_agent().unwrap_err();
        // Bare `matches!(...)` was a no-op — it returned a bool that was
        // discarded, so a wrong variant would still pass. Wrap it.
        assert!(matches!(err, MbError::MissingUserAgent));
    }

    #[test]
    fn missing_user_agent_allowed_on_mirror() {
        let c = MusicBrainzClient::new(None).with_base_url("http://localhost:5000/ws/2");
        let ua = c.resolve_user_agent().unwrap();
        assert!(ua.contains("local-mirror"));
    }

    #[test]
    fn whitespace_user_agent_treated_as_missing() {
        let c = MusicBrainzClient::new(Some("   ".into()));
        assert!(matches!(
            c.resolve_user_agent(),
            Err(MbError::MissingUserAgent)
        ));
    }

    #[test]
    fn url_encode_passes_safe_chars() {
        assert_eq!(url_encode("abc-DEF_123.~"), "abc-DEF_123.~");
        assert_eq!(url_encode("a b"), "a%20b");
        assert_eq!(url_encode("a+b/c"), "a%2Bb%2Fc");
    }

    #[test]
    fn parses_disc_lookup_response_minimal() {
        let body = r#"{
            "id": "lSOVc5h6IXSuzcamJS1Gp4_tRuA-",
            "releases": []
        }"#;
        let parsed: DiscLookupResponse = parse_json(body).unwrap();
        assert_eq!(parsed.id, "lSOVc5h6IXSuzcamJS1Gp4_tRuA-");
        assert!(parsed.releases.is_empty());
    }

    #[test]
    fn parses_full_disc_lookup_response() {
        // Fixture mirrors the real MB JSON for a small disc, hand-trimmed.
        // Carries one ISRC + one label-info + barcode/asin/status/packaging
        // so the Phase A extensions round-trip in a realistic shape.
        let body = r#"{
            "id": "TESTDISCID",
            "releases": [{
                "id": "rel-1",
                "title": "Abbey Road",
                "date": "1969-09-26",
                "country": "GB",
                "barcode": "077774644020",
                "asin": "B000002UAS",
                "status": "Official",
                "packaging": "Jewel Case",
                "text-representation": {"language": "eng", "script": "Latn"},
                "label-info": [{
                    "catalog-number": "PCS 7088",
                    "label": {"id": "lbl-1", "name": "Apple"}
                }],
                "artist-credit": [{
                    "name": "The Beatles",
                    "artist": { "id": "art-1", "name": "The Beatles", "sort-name": "Beatles, The" }
                }],
                "release-group": {
                    "id": "rg-1",
                    "title": "Abbey Road",
                    "primary-type": "Album",
                    "first-release-date": "1969-09-26"
                },
                "media": [{
                    "position": 1,
                    "format": "CD",
                    "track-count": 2,
                    "tracks": [
                        {
                            "id": "trk-1",
                            "number": "1",
                            "position": 1,
                            "title": "Come Together",
                            "length": 259000,
                            "recording": {
                                "id": "rec-1",
                                "title": "Come Together",
                                "length": 259000,
                                "isrcs": ["GBAYE6900001"],
                                "artist-credit": [{"name":"The Beatles"}]
                            },
                            "artist-credit": [{"name":"The Beatles"}]
                        },
                        {
                            "id": "trk-2",
                            "number": "2",
                            "position": 2,
                            "title": "Something",
                            "length": 182000,
                            "recording": {
                                "id": "rec-2",
                                "title": "Something",
                                "length": 182000,
                                "isrcs": [],
                                "artist-credit": [{"name":"The Beatles"}]
                            },
                            "artist-credit": [{"name":"The Beatles"}]
                        }
                    ]
                }]
            }]
        }"#;
        let parsed: DiscLookupResponse = parse_json(body).unwrap();
        assert_eq!(parsed.releases.len(), 1);
        let r = &parsed.releases[0];
        assert_eq!(r.title, "Abbey Road");
        assert_eq!(r.country.as_deref(), Some("GB"));
        assert_eq!(r.barcode.as_deref(), Some("077774644020"));
        assert_eq!(r.asin.as_deref(), Some("B000002UAS"));
        assert_eq!(r.status.as_deref(), Some("Official"));
        assert_eq!(r.packaging.as_deref(), Some("Jewel Case"));
        let tr = r.text_representation.as_ref().unwrap();
        assert_eq!(tr.language.as_deref(), Some("eng"));
        assert_eq!(tr.script.as_deref(), Some("Latn"));
        assert_eq!(r.label_info.len(), 1);
        assert_eq!(r.label_info[0].catalog_number.as_deref(), Some("PCS 7088"));
        assert_eq!(r.label_info[0].label.as_ref().unwrap().name, "Apple");
        assert_eq!(r.artist_credit.len(), 1);
        assert_eq!(r.artist_credit[0].name, "The Beatles");
        assert_eq!(r.media.len(), 1);
        assert_eq!(r.media[0].tracks.len(), 2);
        assert_eq!(r.media[0].tracks[1].title, "Something");
        let rg = r.release_group.as_ref().unwrap();
        assert_eq!(rg.primary_type.as_deref(), Some("Album"));
        // Recording-level ISRCs land where MB actually puts them.
        let rec0 = r.media[0].tracks[0].recording.as_ref().unwrap();
        assert_eq!(rec0.isrcs, vec!["GBAYE6900001".to_string()]);
        let rec1 = r.media[0].tracks[1].recording.as_ref().unwrap();
        assert!(rec1.isrcs.is_empty());
    }

    #[test]
    fn parses_isrc_list_on_recording() {
        let body = r#"{
            "id": "rec-1",
            "title": "T",
            "isrcs": ["USRC17607839", "GBN9Y2200015"],
            "artist-credit": []
        }"#;
        let parsed: Recording = parse_json(body).unwrap();
        assert_eq!(parsed.isrcs, vec!["USRC17607839", "GBN9Y2200015"]);
    }

    #[test]
    fn parses_label_info_with_catalog_number() {
        let body = r#"{
            "id": "rel-1",
            "title": "X",
            "label-info": [{
                "catalog-number": "SHVL 804",
                "label": {"id": "lbl-1", "name": "Harvest"}
            }]
        }"#;
        let parsed: Release = parse_json(body).unwrap();
        assert_eq!(parsed.label_info.len(), 1);
        assert_eq!(
            parsed.label_info[0].catalog_number.as_deref(),
            Some("SHVL 804")
        );
        let lbl = parsed.label_info[0].label.as_ref().unwrap();
        assert_eq!(lbl.id, "lbl-1");
        assert_eq!(lbl.name, "Harvest");
    }

    #[test]
    fn parses_label_info_without_label_or_catalog_number() {
        // Some MB releases have an entry with only one or neither field
        // populated. Both `label` and `catalog_number` are Optional.
        let body = r#"{
            "id": "rel-1",
            "title": "X",
            "label-info": [{}]
        }"#;
        let parsed: Release = parse_json(body).unwrap();
        assert_eq!(parsed.label_info.len(), 1);
        assert!(parsed.label_info[0].catalog_number.is_none());
        assert!(parsed.label_info[0].label.is_none());
    }

    #[test]
    fn parses_barcode_asin_status_packaging() {
        let body = r#"{
            "id": "rel-1",
            "title": "X",
            "barcode": "077774644020",
            "asin": "B000002UAS",
            "status": "Official",
            "packaging": "Gatefold Cover"
        }"#;
        let parsed: Release = parse_json(body).unwrap();
        assert_eq!(parsed.barcode.as_deref(), Some("077774644020"));
        assert_eq!(parsed.asin.as_deref(), Some("B000002UAS"));
        assert_eq!(parsed.status.as_deref(), Some("Official"));
        assert_eq!(parsed.packaging.as_deref(), Some("Gatefold Cover"));
    }

    #[test]
    fn parses_text_representation() {
        let body = r#"{
            "id": "rel-1",
            "title": "X",
            "text-representation": {"language": "eng", "script": "Latn"}
        }"#;
        let parsed: Release = parse_json(body).unwrap();
        let tr = parsed.text_representation.unwrap();
        assert_eq!(tr.language.as_deref(), Some("eng"));
        assert_eq!(tr.script.as_deref(), Some("Latn"));
    }

    #[test]
    fn parses_release_missing_optional_fields() {
        // Minimum-shape release: MB can omit barcode/asin/status/packaging/
        // text-representation/label-info entirely. All must default cleanly
        // without erroring.
        let body = r#"{ "id": "rel-1", "title": "X" }"#;
        let parsed: Release = parse_json(body).unwrap();
        assert!(parsed.barcode.is_none());
        assert!(parsed.asin.is_none());
        assert!(parsed.status.is_none());
        assert!(parsed.packaging.is_none());
        assert!(parsed.text_representation.is_none());
        assert!(parsed.label_info.is_empty());
    }

    #[test]
    fn parses_empty_string_barcode_distinct_from_missing() {
        // MB returns `"barcode": ""` (not null, not omitted) when there's
        // no barcode for the release. Verify we faithfully preserve the
        // distinction so the tag writer's empty-string skip works.
        let body = r#"{ "id": "rel-1", "title": "X", "barcode": "" }"#;
        let parsed: Release = parse_json(body).unwrap();
        assert_eq!(parsed.barcode.as_deref(), Some(""));
    }

    #[test]
    fn render_artist_credit_joins_with_phrases() {
        let credits = vec![
            ArtistCredit {
                name: "Daft Punk".into(),
                joinphrase: Some(" feat. ".into()),
                artist: None,
            },
            ArtistCredit {
                name: "Pharrell Williams".into(),
                joinphrase: None,
                artist: None,
            },
        ];
        assert_eq!(
            render_artist_credit(&credits),
            "Daft Punk feat. Pharrell Williams"
        );
        assert_eq!(canonical_album_artist(&credits), "Daft Punk");
    }

    #[test]
    fn featuring_join_matches_whole_words_only() {
        let join = |j: &str| ArtistCredit {
            name: "A".into(),
            joinphrase: Some(j.into()),
            artist: None,
        };
        for feat in [
            " feat. ",
            " Feat ",
            " FEATURING ",
            " ft. ",
            " Ft ",
            " (feat. ",
            ", ft. ",
        ] {
            assert!(has_featuring_join(&join(feat)), "{feat:?} is featuring");
        }
        for collab in [
            " with ",
            " & ",
            " vs. ",
            " and ",
            ", ",
            " x ",
            " after ",
            " defeats ",
            " featurette ",
            " left ",
            " soft ",
        ] {
            assert!(
                !has_featuring_join(&join(collab)),
                "{collab:?} is not featuring"
            );
        }
    }

    #[test]
    fn canonical_album_artist_keeps_true_collaborations() {
        let credits = vec![
            ArtistCredit {
                name: "Robert Plant".into(),
                joinphrase: Some(" & ".into()),
                artist: None,
            },
            ArtistCredit {
                name: "Alison Krauss".into(),
                joinphrase: None,
                artist: None,
            },
        ];
        assert_eq!(
            canonical_album_artist(&credits),
            "Robert Plant & Alison Krauss"
        );
    }

    #[test]
    fn canonical_album_artist_keeps_collaborators_before_feat() {
        let credit = |name: &str, join: Option<&str>| ArtistCredit {
            name: name.into(),
            joinphrase: join.map(str::to_string),
            artist: None,
        };
        let credits = vec![
            credit("Robert Plant", Some(" & ")),
            credit("Alison Krauss", Some(" feat. ")),
            credit("T Bone Burnett", None),
        ];
        assert_eq!(
            canonical_album_artist(&credits),
            "Robert Plant & Alison Krauss",
            "only the featured guest is dropped, not the co-billed artist"
        );
    }

    #[test]
    fn canonical_album_artist_uses_the_entity_name_on_every_path() {
        // A credited-as spelling and the artist entity's own name must
        // not land the same person in two folders. The entity name is the
        // MusicBrainz spelling, whether or not a featuring join is present.
        let entity = |credit: &str, canon: &str, join: Option<&str>| ArtistCredit {
            name: credit.into(),
            joinphrase: join.map(str::to_string),
            artist: Some(Artist {
                id: "id".into(),
                name: canon.into(),
                sort_name: None,
            }),
        };
        assert_eq!(
            canonical_album_artist(&[entity("Alice in Chains", "Alice In Chains", None)]),
            "Alice In Chains"
        );
        assert_eq!(
            canonical_album_artist(&[
                entity("alice in chains", "Alice In Chains", Some(" & ")),
                entity("jerry", "Jerry Cantrell", Some(" feat. ")),
                entity("Guest", "Guest", None),
            ]),
            "Alice In Chains & Jerry Cantrell"
        );
    }

    #[test]
    fn lucene_escape_handles_quotes_and_backslashes() {
        assert_eq!(lucene_escape(r#"AC/DC"#), r#"AC/DC"#);
        assert_eq!(lucene_escape(r#"a"b"#), r#"a\"b"#);
        assert_eq!(lucene_escape(r#"a\b"#), r#"a\\b"#);
        // Lucene operators inside quoted phrases are taken literally so they
        // don't need escaping — only the two phrase-terminators do.
        assert_eq!(lucene_escape("a + b - c"), "a + b - c");
    }

    #[test]
    fn search_releases_url_trims_padded_inputs() {
        // Regression: legacy iTunes-style m4a tags surface artist/album
        // with trailing-space padding. The MB query builder must strip it
        // so the literal phrase query "311" matches, not the doomed
        // "311                           " which Solr would never satisfy.
        let c = MusicBrainzClient::new(Some("ua".into()));
        let padded = c.search_releases_url("311                           ", "  ", 12);
        let clean = c.search_releases_url("311", "", 12);
        assert_eq!(padded, clean);
        assert!(padded.contains("artist%3A%22311%22"));
    }

    #[test]
    fn search_releases_url_leaves_out_a_blank_field() {
        // An empty phrase (`artist:""`) matches nothing, so a search by
        // album title alone (a disc whose artist the user doesn't know)
        // found nothing at all.
        let c = MusicBrainzClient::new(Some("ua".into())).with_base_url("http://mb");
        let query = |artist: &str, album: &str| {
            let url = c.search_releases_url(artist, album, 5);
            let q = url
                .split("query=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap();
            q.replace("%3A", ":")
                .replace("%22", "\"")
                .replace("%20", " ")
                .replace('+', " ")
        };
        for (artist, album, want) in [
            (
                "311",
                "Grassroots",
                "release:\"Grassroots\" AND artist:\"311\"",
            ),
            ("", "Grassroots", "release:\"Grassroots\""),
            ("311", "  ", "artist:\"311\""),
        ] {
            assert_eq!(query(artist, album), want, "{artist:?} / {album:?}");
        }
    }

    #[test]
    fn various_artists_fallback_skips_blank_album_and_existing_va() {
        assert!(should_retry_various_artists(
            "Jim Sturgess feat. T.V. Carpio",
            "Across the Universe"
        ));
        assert!(!should_retry_various_artists(
            "Various Artists",
            "Across the Universe"
        ));
        assert!(!should_retry_various_artists(
            "various",
            "Across the Universe"
        ));
        assert!(!should_retry_various_artists("Jim Sturgess", "   "));
        assert!(!should_retry_various_artists("Jim Sturgess", ""));
    }

    /// A search response with `n` hits, built the way the wire gives it.
    fn response_with_hits(n: usize) -> ReleaseSearchResponse {
        let hits: Vec<String> = (0..n)
            .map(|i| format!(r#"{{"id":"rel-{i}","title":"Album"}}"#))
            .collect();
        serde_json::from_str(&format!(r#"{{"releases":[{}]}}"#, hits.join(","))).unwrap()
    }

    #[test]
    fn various_artists_retry_runs_once_and_only_after_an_empty_first_query() {
        // (artist, album, hits of the first query) -> artists queried.
        let cases: [(&str, &str, usize, &[&str]); 4] = [
            ("Jim Sturgess", "Across the Universe", 2, &["Jim Sturgess"]),
            (
                "Jim Sturgess",
                "Across the Universe",
                0,
                &["Jim Sturgess", "Various Artists"],
            ),
            // Already Various Artists, or no album to narrow the retry.
            ("various", "Across the Universe", 0, &["various"]),
            ("Jim Sturgess", "  ", 0, &["Jim Sturgess"]),
        ];
        for (artist, album, first_hits, want_queries) in cases {
            let mut queried: Vec<String> = Vec::new();
            let mut announced = 0;
            let resp = search_with_various_artists_fallback(
                artist,
                album,
                |a| -> Result<_, MbError> {
                    queried.push(a.to_string());
                    // The retry, when it runs, finds the soundtrack.
                    Ok(response_with_hits(if queried.len() == 1 {
                        first_hits
                    } else {
                        1
                    }))
                },
                || announced += 1,
            )
            .unwrap();
            assert_eq!(queried, want_queries, "{artist:?} / {album:?}");
            assert_eq!(
                announced,
                want_queries.len() - 1,
                "the retry is announced exactly when it happens"
            );
            let want_hits = if want_queries.len() == 2 {
                1
            } else {
                first_hits
            };
            assert_eq!(resp.releases.len(), want_hits);
        }
    }

    #[test]
    fn a_failed_first_query_is_an_error_not_a_retry() {
        let mut calls = 0;
        let out = search_with_various_artists_fallback(
            "Jim Sturgess",
            "Across the Universe",
            |_| -> Result<ReleaseSearchResponse, &str> {
                calls += 1;
                Err("timeout")
            },
            || panic!("no retry after an error"),
        );
        assert_eq!(out.unwrap_err(), "timeout");
        assert_eq!(calls, 1);
    }

    #[test]
    fn search_releases_parses_typical_response() {
        let body = r#"{
            "created": "2024-01-01T00:00:00.000Z",
            "count": 2,
            "offset": 0,
            "releases": [
                {
                    "id": "rel-1",
                    "score": 100,
                    "title": "Abbey Road",
                    "date": "1969-09-26",
                    "country": "GB",
                    "track-count": 17,
                    "artist-credit": [{"name": "The Beatles"}],
                    "media": [{"position": 1, "format": "CD", "track-count": 17}]
                },
                {
                    "id": "rel-2",
                    "score": 95,
                    "title": "Abbey Road",
                    "date": "1987",
                    "country": "US",
                    "artist-credit": [{"name": "The Beatles"}],
                    "media": [{"position": 1, "format": "CD", "track-count": 17}]
                }
            ]
        }"#;
        let parsed: ReleaseSearchResponse = parse_json(body).unwrap();
        assert_eq!(parsed.releases.len(), 2);
        assert_eq!(parsed.releases[0].score, 100);
        assert_eq!(parsed.releases[0].country.as_deref(), Some("GB"));
        assert_eq!(parsed.releases[0].track_count, Some(17));
        assert_eq!(parsed.releases[0].media[0].track_count, Some(17));
    }

    #[test]
    fn search_releases_handles_no_results() {
        let body =
            r#"{"created": "2024-01-01T00:00:00.000Z", "count": 0, "offset": 0, "releases": []}"#;
        let parsed: ReleaseSearchResponse = parse_json(body).unwrap();
        assert!(parsed.releases.is_empty());
    }

    #[test]
    fn search_releases_parses_live_mb_response() {
        // Regression: the search was returning 0 hits in the TUI for queries
        // that MB serves 90 hits to via curl. The culprit was a struct shape
        // mismatch we missed in the unit fixtures — the live MB shape for a
        // search hit's `media[0]` lacks a `position` field, includes an `id`
        // we don't model, and adds `disc-count`. If any required field is
        // missing or any type mismatches, `parse_json` errors and the entire
        // response (all 90 hits) is dropped, surfacing as 0 hits in the UI.
        //
        // This fixture is captured verbatim from a live MB search
        // (release:"Rumours" AND artist:"Fleetwood Mac", limit=1).
        let body = r#"{"created":"2026-05-26T01:37:12.691Z","count":90,"offset":0,"releases":[{"id":"7ec069c0-4424-3169-8ed0-d5e2473e0e84","score":100,"status-id":"4e304316-386d-3409-af2e-78857eec5cfe","packaging-id":"f7101ce3-0384-39ce-9fde-fbbd0044d35f","artist-credit-id":"594d8902-324d-39fb-8c34-ebe2fbb5a8d7","count":1,"title":"Rumours","status":"Official","packaging":"Cardboard/Paper Sleeve","text-representation":{"language":"eng","script":"Latn"},"artist-credit":[{"name":"Fleetwood Mac","artist":{"id":"bd13909f-1c29-4c27-a874-d4aaf27c5b1a","name":"Fleetwood Mac","sort-name":"Fleetwood Mac"}}],"release-group":{"id":"416bb5e5-c7d1-3977-8fd7-7c9daf6c2be6","type-id":"f529b476-6e62-324f-b0aa-1f3e33d313fc","primary-type-id":"f529b476-6e62-324f-b0aa-1f3e33d313fc","title":"Rumours","primary-type":"Album"},"date":"1977","country":"GB","release-events":[{"date":"1977","area":{"id":"8a754a16-0027-3a29-b6d7-2b40ea0481ed","name":"United Kingdom","sort-name":"United Kingdom","iso-3166-1-codes":["GB"]}}],"label-info":[{"catalog-number":"K 56344","label":{"id":"c595c289-47ce-4fba-b999-b87503e8cb71","name":"Warner Bros. Records"}}],"track-count":11,"media":[{"id":"e82a3532-6d1c-3fd2-b8a9-5790783f8a18","format":"12\" Vinyl","disc-count":0,"track-count":11}]}]}"#;
        let parsed: ReleaseSearchResponse = parse_json(body).unwrap();
        assert_eq!(parsed.releases.len(), 1);
        let r = &parsed.releases[0];
        assert_eq!(r.title, "Rumours");
        assert_eq!(r.score, 100);
        assert_eq!(r.country.as_deref(), Some("GB"));
        assert_eq!(r.track_count, Some(11));
        assert_eq!(r.media.len(), 1);
        assert_eq!(r.media[0].format.as_deref(), Some("12\" Vinyl"));
        assert_eq!(r.media[0].track_count, Some(11));
        assert_eq!(r.label_info.len(), 1);
        assert_eq!(r.label_info[0].catalog_number.as_deref(), Some("K 56344"));
        assert_eq!(
            r.label_info[0].label.as_ref().unwrap().name,
            "Warner Bros. Records"
        );
    }

    #[test]
    fn lookup_release_full_round_trips_tracks() {
        // The full release lookup carries the same shape as a disc lookup's
        // `releases[0]`. Use a minimal fixture with one track + recording to
        // confirm `inc=recordings+...` round-trips into our `Release` type.
        let body = r#"{
            "id": "rel-1",
            "title": "X",
            "date": "2000",
            "country": "US",
            "artist-credit": [{"name": "A"}],
            "media": [{
                "position": 1,
                "format": "CD",
                "track-count": 1,
                "tracks": [{
                    "id": "trk-1",
                    "number": "1",
                    "position": 1,
                    "title": "T",
                    "length": 100000,
                    "recording": {
                        "id": "rec-1",
                        "title": "T",
                        "length": 100000,
                        "isrcs": ["USRC17600001"],
                        "artist-credit": [{"name": "A"}]
                    },
                    "artist-credit": [{"name": "A"}]
                }]
            }]
        }"#;
        let parsed: Release = parse_json(body).unwrap();
        assert_eq!(parsed.id, "rel-1");
        assert_eq!(parsed.media.len(), 1);
        assert_eq!(parsed.media[0].tracks.len(), 1);
        let rec = parsed.media[0].tracks[0].recording.as_ref().unwrap();
        assert_eq!(rec.isrcs, vec!["USRC17600001".to_string()]);
    }

    #[test]
    fn missing_user_agent_error_message_is_useful() {
        let err = MbError::MissingUserAgent;
        let s = format!("{err}");
        assert!(s.contains("musicbrainz_user_agent"));
        assert!(s.contains("config"));
    }

    /// A two-disc set as `/discid` answers it: every medium, each with its
    /// tracks and the disc IDs MusicBrainz has for it.
    #[test]
    fn disc_lookup_keeps_each_mediums_disc_ids() {
        let body = r#"{
            "id": "disc-two",
            "releases": [{
                "id": "rel-set",
                "title": "Set",
                "media": [
                    {"position": 1, "format": "CD", "track-count": 1,
                     "discs": [{"id": "disc-one", "sectors": 1000}],
                     "tracks": [{"id": "a", "number": "1", "position": 1, "title": "One"}]},
                    {"position": 2, "format": "CD", "track-count": 1,
                     "discs": [{"id": "disc-two-alt"}, {"id": "disc-two"}],
                     "tracks": [{"id": "b", "number": "1", "position": 1, "title": "Two"}]}
                ]
            }]
        }"#;
        let parsed: DiscLookupResponse = parse_json(body).unwrap();
        let media = &parsed.releases[0].media;
        let ids: Vec<Vec<&str>> = media
            .iter()
            .map(|m| m.discs.iter().map(|d| d.id.as_str()).collect())
            .collect();
        assert_eq!(ids, [vec!["disc-one"], vec!["disc-two-alt", "disc-two"]]);
    }

    #[test]
    fn full_release_lookup_asks_for_disc_ids() {
        // A release found by search has to name its discs too, or the disc
        // in the drive can only be told apart by its track count.
        let client = MusicBrainzClient::new(None).with_base_url("http://mb.test/ws/2");
        let url = client.lookup_release_url("rel-1");
        assert!(
            url.starts_with("http://mb.test/ws/2/release/rel-1?"),
            "{url}"
        );
        let inc = url
            .split("inc=")
            .nth(1)
            .and_then(|s| s.split('&').next())
            .unwrap_or_default();
        assert!(inc.split('+').any(|i| i == "discids"), "{url}");
    }

    fn medium(position: u32, tracks: u32, disc_ids: &[&str]) -> Medium {
        Medium {
            position: Some(position),
            format: Some("CD".into()),
            track_count: Some(tracks),
            discs: disc_ids
                .iter()
                .map(|id| MbDisc { id: (*id).into() })
                .collect(),
            tracks: (1..=tracks)
                .map(|i| Track {
                    id: format!("m{position}t{i}"),
                    number: i.to_string(),
                    position: Some(i),
                    title: format!("{position}-{i}"),
                    length: None,
                    recording: None,
                    artist_credit: vec![],
                })
                .collect(),
        }
    }

    fn release_of(media: Vec<Medium>) -> Release {
        let mut r: Release = parse_json(r#"{"id": "r", "title": "T"}"#).unwrap();
        r.media = media;
        r
    }

    #[test]
    fn medium_for_disc_picks_the_disc_in_the_drive() {
        /// (name, the release's media, disc ID in the drive, TOC track
        /// count, the medium expected).
        struct Case(
            &'static str,
            Vec<Medium>,
            &'static str,
            usize,
            Option<usize>,
        );
        let cases = vec![
            Case(
                "disc ID listed under disc 2",
                vec![medium(1, 10, &["d1"]), medium(2, 10, &["d2"])],
                "d2",
                10,
                Some(1),
            ),
            Case(
                "disc ID wins over a track count that fits disc 1 better",
                vec![medium(1, 12, &["d1"]), medium(2, 9, &["d2"])],
                "d2",
                12,
                Some(1),
            ),
            Case(
                "unknown disc ID: the only disc with the TOC's track count",
                vec![medium(1, 10, &[]), medium(2, 12, &[])],
                "zz",
                12,
                Some(1),
            ),
            Case(
                "unknown disc ID, counts tie: the first disc with tracks",
                vec![medium(1, 10, &[]), medium(2, 10, &[])],
                "zz",
                10,
                Some(0),
            ),
            Case(
                "a medium without tracks is never the disc",
                vec![
                    {
                        let mut dvd = medium(1, 0, &["d1"]);
                        dvd.track_count = Some(5);
                        dvd
                    },
                    medium(2, 5, &[]),
                ],
                "d1",
                5,
                Some(1),
            ),
            Case("no media at all", vec![], "d1", 5, None),
        ];
        for Case(name, media, disc_id, tracks, want) in cases {
            let got = release_of(media).medium_for_disc(disc_id, tracks);
            assert_eq!(got, want, "{name}");
        }
    }
}
