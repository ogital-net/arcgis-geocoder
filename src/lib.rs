#![cfg_attr(feature = "reqwest", doc = include_str!("../README.md"))]
#![cfg_attr(
    not(feature = "reqwest"),
    doc = "Async Rust client for the ArcGIS World Geocoding Service."
)]

// -- Feature guards ------------------------------------------------------------

#[cfg(all(feature = "serde_json", feature = "sonic-rs"))]
compile_error!("features `serde_json` and `sonic-rs` are mutually exclusive; enable only one");
#[cfg(all(feature = "serde_json", feature = "simd-json"))]
compile_error!("features `serde_json` and `simd-json` are mutually exclusive; enable only one");
#[cfg(all(feature = "sonic-rs", feature = "simd-json"))]
compile_error!("features `sonic-rs` and `simd-json` are mutually exclusive; enable only one");
#[cfg(not(any(feature = "serde_json", feature = "sonic-rs", feature = "simd-json")))]
compile_error!(
    "at least one of the `serde_json`, `sonic-rs`, or `simd-json` features must be enabled"
);

// -- JSON backend shim ---------------------------------------------------------

/// Active JSON backend, selected at compile time by the `serde_json`, `sonic-rs`,
/// or `simd-json` feature flag.
#[cfg(feature = "serde_json")]
mod json {
    pub use serde_json::{Error, Value, from_slice, to_string, to_vec};

    pub fn try_to_value<T: serde::Serialize>(v: &T) -> Result<Value, Error> {
        serde_json::to_value(v)
    }

    pub fn to_value<T: serde::Serialize>(v: &T) -> Value {
        // Serializing primitive types into a JSON Value is infallible.
        try_to_value(v).expect("infallible primitive serialization")
    }
}

#[cfg(feature = "sonic-rs")]
mod json {
    pub use sonic_rs::{Error, Value, from_slice, to_string, to_vec};

    pub fn try_to_value<T: serde::Serialize>(v: &T) -> Result<Value, Error> {
        sonic_rs::to_value(v)
    }

    pub fn to_value<T: serde::Serialize>(v: &T) -> Value {
        // Serializing primitive types into a JSON Value is infallible.
        try_to_value(v).expect("infallible primitive serialization")
    }
}

#[cfg(feature = "simd-json")]
mod json {
    pub use simd_json::{Error, OwnedValue as Value, to_string, to_vec};
    pub fn from_slice<T>(input: &[u8]) -> Result<T, Error>
    where
        T: for<'de> serde::Deserialize<'de>,
    {
        let mut bytes = input.to_vec();
        simd_json::serde::from_slice(&mut bytes)
    }

    pub fn try_to_value<T: serde::Serialize>(v: &T) -> Result<Value, Error> {
        simd_json::serde::to_owned_value(v)
    }

    pub fn to_value<T: serde::Serialize>(v: &T) -> Value {
        // Serializing primitive types into a JSON Value is infallible.
        try_to_value(v).expect("infallible primitive serialization")
    }
}

/// The JSON value type provided by the active JSON backend.
pub use json::Value as JsonValue;

/// The JSON error type provided by the active JSON backend.
///
/// **Note**: this alias is backend-specific. Code that pattern-matches on the
/// inner error type is not portable across the `serde_json`, `sonic-rs`, and
/// `simd-json` features.
pub use json::Error as JsonError;

// -- Imports -------------------------------------------------------------------

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::Mutex;

pub use bytes;
pub use http;

pub mod http_client;
#[cfg(feature = "hyper-util")]
pub use http_client::HyperUtilError;
pub use http_client::{BoxError, HttpClient};

use http_client::{HttpClientExt as _, HttpRequest};

pub mod models;
pub use models::*;

// -- Public types --------------------------------------------------------------

pub type Result<T> = std::result::Result<T, Error>;

/// Crate-level error type.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An HTTP transport or request-construction error.
    #[error("HTTP error: {0}")]
    Http(#[source] BoxError),

    /// A non-2xx HTTP response without a recognized API error envelope.
    #[error("HTTP status {status}: {body}")]
    HttpStatus {
        status: http::StatusCode,
        /// Response body, redacted for OAuth token requests.
        body: String,
    },

    /// A non-zero error code returned in the ArcGIS API response body.
    #[error("API error {code}: {message}{}", format_details(details))]
    Api {
        code: i32,
        message: String,
        /// Additional per-component error details supplied by ArcGIS. May be empty.
        details: Vec<String>,
    },

    /// A JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] json::Error),

    /// A typed reverse-geocode input has a non-finite coordinate.
    #[error("reverse-geocode coordinates must be finite")]
    InvalidCoordinates,
}

#[cfg(feature = "reqwest")]
impl From<reqwest::Error> for Error {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(Box::new(err))
    }
}

fn format_details(details: &[String]) -> String {
    if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join("; "))
    }
}

// -- ArcGIS error envelope -----------------------------------------------------

#[derive(Deserialize)]
struct ArcGisErrorBody {
    code: i32,
    message: String,
    #[serde(default)]
    details: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    #[serde(default)]
    error: Option<ArcGisErrorBody>,
}

// -- Response deserialization --------------------------------------------------

/// Fast pre-check before attempting to parse an ArcGIS error envelope so
/// normal responses avoid a second full JSON parse (and buffer copy under
/// `simd-json`).
fn contains_error_key(bytes: &[u8]) -> bool {
    bytes.windows(7).any(|w| w == b"\"error\"")
}

/// Checks for an ArcGIS error envelope, then checks the HTTP status before
/// deserializing a successful response into `T`.
pub(crate) fn check_and_deserialize<T: for<'de> Deserialize<'de>>(
    status: http::StatusCode,
    bytes: &[u8],
) -> Result<T> {
    if contains_error_key(bytes)
        && let Ok(env) = json::from_slice::<ErrorEnvelope>(bytes)
        && let Some(err) = env.error
    {
        return Err(Error::Api {
            code: err.code,
            message: err.message,
            details: err.details.unwrap_or_default(),
        });
    }
    if !status.is_success() {
        return Err(Error::HttpStatus {
            status,
            body: String::from_utf8_lossy(bytes).into_owned(),
        });
    }
    Ok(json::from_slice(bytes)?)
}

// -- Query-parameter helpers --------------------------------------------------

/// Pushes optional `(key, value)` query/form parameters onto a
/// `Vec<(&'static str, Cow<'_, str>)>`. Used by every endpoint method.
macro_rules! push_param {
    ($q:ident, str, $key:literal, $opt:expr) => {
        if let Some(v) = &$opt {
            $q.push(($key, Cow::Borrowed(v.as_str())));
        }
    };
    ($q:ident, bool, $key:literal, $opt:expr) => {
        if let Some(v) = $opt {
            $q.push(($key, Cow::Borrowed(if v { "true" } else { "false" })));
        }
    };
    ($q:ident, num, $key:literal, $opt:expr) => {
        if let Some(v) = $opt {
            $q.push(($key, Cow::Owned(v.to_string())));
        }
    };
}

// -- ClientBuilder -------------------------------------------------------------

/// Default ArcGIS World Geocoding Service base URL.
pub const DEFAULT_BASE_URL: &str =
    "https://geocode-api.arcgis.com/arcgis/rest/services/World/GeocodeServer";

/// Default ArcGIS OAuth 2.0 token endpoint used by the client-credentials flow.
pub const DEFAULT_TOKEN_URL: &str = "https://www.arcgis.com/sharing/rest/oauth2/token";

/// Refresh tokens this many seconds before their reported expiry to avoid
/// races against in-flight requests.
const TOKEN_REFRESH_SKEW: Duration = Duration::from_secs(60);

/// Fallback lifetime applied only when the token endpoint reports `expires_in = 0`
/// (or omits the field). Positive values are honoured as-is.
const MIN_TOKEN_LIFETIME: Duration = Duration::from_secs(300);

/// ArcGIS OAuth 2.0 application credentials used by the client-credentials flow.
///
/// The [`Debug`] impl redacts the client id and secret to avoid leaking
/// credentials through logs.
///
/// See [Client credentials flow](https://developers.arcgis.com/documentation/security-and-authentication/app-authentication/client-credentials-flow/).
#[derive(Clone)]
pub struct OAuthCredentials {
    client_id: String,
    client_secret: String,
    token_url: Option<String>,
}

impl std::fmt::Debug for OAuthCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthCredentials")
            .field("client_id", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .field("token_url", &self.token_url)
            .finish()
    }
}

impl OAuthCredentials {
    /// Creates a new credentials value targeting the default ArcGIS token
    /// endpoint ([`DEFAULT_TOKEN_URL`]).
    #[must_use]
    pub fn new(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            token_url: None,
        }
    }

    /// Override the token endpoint (e.g. for ArcGIS Enterprise deployments).
    #[must_use]
    pub fn with_token_url(mut self, url: impl Into<String>) -> Self {
        self.token_url = Some(url.into());
        self
    }

    /// Returns the configured token endpoint, or [`DEFAULT_TOKEN_URL`] if none
    /// was set.
    #[must_use]
    pub fn token_url(&self) -> &str {
        self.token_url.as_deref().unwrap_or(DEFAULT_TOKEN_URL)
    }
}

/// Token-endpoint success response (`{ "access_token": "...", "expires_in": N }`).
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}

/// OAuth 2.0 spec error envelope (`{ "error": "...", "error_description": "..." }`)
/// used by some ArcGIS token-endpoint error paths in lieu of the `f=json`
/// envelope `{"error": {"code": ...}}`.
#[derive(Deserialize)]
struct OAuthErrorEnvelope {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Clone)]
struct CachedToken {
    access_token: Arc<str>,
    refresh_at: Instant,
}

struct OAuthState {
    client_id: String,
    client_secret: String,
    token_url: String,
    /// Single-flight refresh + cache. Held across the network `await` so that
    /// concurrent callers issue at most one refresh request.
    cache: Mutex<Option<CachedToken>>,
}

impl std::fmt::Debug for OAuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthState")
            .field("client_id", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .field("token_url", &self.token_url)
            .finish_non_exhaustive()
    }
}

/// Authentication strategy used by [`GeocoderClient`].
#[derive(Clone)]
enum Auth {
    /// A pre-acquired API key or OAuth access token, used as-is.
    Static(Arc<str>),
    /// OAuth client-credentials flow: tokens are acquired and refreshed on demand.
    OAuth(Arc<OAuthState>),
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::Static(_) => f.write_str("Static(<redacted>)"),
            Auth::OAuth(state) => f.debug_tuple("OAuth").field(state).finish(),
        }
    }
}

impl Auth {
    /// Returns a currently-valid access token, refreshing via the token endpoint
    /// if the cached value is missing or near expiry.
    ///
    /// The refresh path is single-flighted via a `tokio::sync::Mutex`:
    /// concurrent callers serialize on the cache lock, so at most one refresh
    /// request is in flight at a time.
    async fn token<H: HttpClient>(&self, http: &H) -> Result<Arc<str>> {
        match self {
            Auth::Static(t) => Ok(Arc::clone(t)),
            Auth::OAuth(state) => {
                let mut guard = state.cache.lock().await;
                if let Some(cached) = guard.as_ref()
                    && Instant::now() < cached.refresh_at
                {
                    return Ok(Arc::clone(&cached.access_token));
                }

                let new_cached = fetch_token(http, state).await?;
                let token = Arc::clone(&new_cached.access_token);
                *guard = Some(new_cached);
                Ok(token)
            }
        }
    }
}

/// Performs a token-endpoint POST and parses the response. Inspects both the
/// `f=json` envelope (`{"error":{"code":...}}`) and the OAuth-spec envelope
/// (`{"error":"invalid_client",...}`) so credential errors surface as
/// [`Error::Api`] rather than [`Error::Json`].
async fn fetch_token<H: HttpClient>(http: &H, state: &OAuthState) -> Result<CachedToken> {
    let resp = http
        .post(&state.token_url)
        .form(&[
            ("f", "json"),
            ("grant_type", "client_credentials"),
            ("client_id", state.client_id.as_str()),
            ("client_secret", state.client_secret.as_str()),
        ])
        .redact_body()
        .send_raw()
        .await?;
    let status = resp.status();
    let bytes = resp.into_body();

    // Try the `f=json` envelope first.
    if let Ok(env) = json::from_slice::<ErrorEnvelope>(&bytes)
        && let Some(err) = env.error
    {
        return Err(Error::Api {
            code: err.code,
            message: err.message,
            details: err.details.unwrap_or_default(),
        });
    }
    // Then the OAuth-spec error envelope.
    if let Ok(env) = json::from_slice::<OAuthErrorEnvelope>(&bytes) {
        let message = env.error_description.unwrap_or_else(|| env.error.clone());
        return Err(Error::Api {
            code: 0,
            message: format!("oauth: {} ({message})", env.error),
            details: Vec::new(),
        });
    }

    if !status.is_success() {
        return Err(Error::HttpStatus {
            status,
            body: "[redacted]".into(),
        });
    }
    let resp: TokenResponse = json::from_slice(&bytes)?;
    // Only apply the lifetime floor when the endpoint omits or zeros `expires_in`;
    // honour any positive value the IdP actually reports (it may legitimately
    // issue short-lived tokens). Cap the refresh skew at half the lifetime so
    // short-lived tokens (`expires_in <= 60`) are still cached.
    let lifetime = if resp.expires_in == 0 {
        MIN_TOKEN_LIFETIME
    } else {
        Duration::from_secs(resp.expires_in)
    };
    let skew = TOKEN_REFRESH_SKEW.min(lifetime / 2);
    Ok(CachedToken {
        access_token: Arc::from(resp.access_token),
        refresh_at: Instant::now() + lifetime.saturating_sub(skew),
    })
}

/// Default `User-Agent` header sent on requests made by the built-in `reqwest`
/// client.
pub const DEFAULT_USER_AGENT: &str = concat!("arcgis-geocoder/", env!("CARGO_PKG_VERSION"));

/// Default [`reqwest::Client`] builder configuration used by [`ClientBuilder`]
/// when the `reqwest` feature is enabled.
#[cfg(feature = "reqwest")]
#[derive(Debug, Clone, Default)]
pub struct ReqwestBuilder {
    accept_invalid_certs: bool,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
}

/// Builder for configuring and constructing a [`GeocoderClient`].
///
/// With the default `reqwest` feature enabled, obtain a builder via
/// [`GeocoderClient::builder`] or [`ClientBuilder::new`]. To supply your own
/// [`HttpClient`] implementation (e.g. a `hyper-util` client or custom
/// wrapper), use [`GeocoderClient::with_http_client`] or
/// [`ClientBuilder::with_http_client`].
///
/// # Example
///
/// ```no_run
/// # fn main() -> arcgis_geocoder::Result<()> {
/// let client = arcgis_geocoder::GeocoderClient::builder()
///     .danger_accept_invalid_certs(true)
///     .build("my-token")?;
/// # Ok(()) }
/// ```
#[cfg(feature = "reqwest")]
#[derive(Debug, Clone, Default)]
pub struct ClientBuilder<H = ReqwestBuilder> {
    base_url: Option<String>,
    inner: H,
}

/// Builder for configuring and constructing a [`GeocoderClient`] backed by a
/// caller-supplied [`HttpClient`].
///
/// Obtain one via [`GeocoderClient::with_http_client`] or
/// [`ClientBuilder::with_http_client`].
#[cfg(not(feature = "reqwest"))]
#[derive(Debug, Clone)]
pub struct ClientBuilder<H> {
    base_url: Option<String>,
    inner: H,
}

impl<H> ClientBuilder<H> {
    /// Override the geocoder base URL (defaults to [`DEFAULT_BASE_URL`]).
    #[must_use]
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Replace the HTTP transport with a caller-supplied [`HttpClient`].
    ///
    /// Useful for sharing a connection pool, configuring proxies, custom
    /// timeouts, or middleware. Any previously configured [`base_url`](Self::base_url)
    /// is preserved; built-in `reqwest` builder settings such as
    /// `danger_accept_invalid_certs` do not apply to the supplied client.
    #[must_use]
    pub fn http_client<H2: HttpClient>(self, client: H2) -> ClientBuilder<H2> {
        ClientBuilder {
            base_url: self.base_url,
            inner: client,
        }
    }

    fn resolved_base_url(&self) -> String {
        match &self.base_url {
            Some(url) => url.trim_end_matches('/').to_owned(),
            None => DEFAULT_BASE_URL.to_owned(),
        }
    }
}

#[cfg(feature = "reqwest")]
impl ClientBuilder<ReqwestBuilder> {
    /// Creates a new builder with default settings (TLS verification enabled,
    /// standard ArcGIS endpoint).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Disables TLS certificate verification on the built-in `reqwest` client.
    ///
    /// **Security warning**: only use on trusted private networks.
    #[must_use]
    pub fn danger_accept_invalid_certs(mut self, accept: bool) -> Self {
        self.inner.accept_invalid_certs = accept;
        self
    }

    /// Sets a total request timeout on the built-in `reqwest` client.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.inner.timeout = Some(timeout);
        self
    }

    /// Sets a connection timeout on the built-in `reqwest` client.
    #[must_use]
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.inner.connect_timeout = Some(timeout);
        self
    }

    fn build_http(&self) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .danger_accept_invalid_certs(self.inner.accept_invalid_certs);
        if let Some(timeout) = self.inner.timeout {
            builder = builder.timeout(timeout);
        }
        if let Some(connect_timeout) = self.inner.connect_timeout {
            builder = builder.connect_timeout(connect_timeout);
        }
        builder.build().map_err(Error::from)
    }

    /// Constructs the [`GeocoderClient`] with the given ArcGIS API key or
    /// pre-acquired OAuth access token.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be built.
    pub fn build(self, token: impl Into<String>) -> Result<GeocoderClient> {
        let http = self.build_http()?;
        Ok(ClientBuilder {
            base_url: self.base_url,
            inner: http,
        }
        .build(token))
    }

    /// Constructs the [`GeocoderClient`] using OAuth 2.0 client-credentials.
    ///
    /// The client will request an access token on first use and refresh it
    /// automatically before expiry.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be built.
    pub fn build_oauth(self, credentials: OAuthCredentials) -> Result<GeocoderClient> {
        let http = self.build_http()?;
        Ok(ClientBuilder {
            base_url: self.base_url,
            inner: http,
        }
        .build_oauth(credentials))
    }
}

impl<H: HttpClient> ClientBuilder<H> {
    /// Creates a builder backed by a caller-supplied [`HttpClient`] instance.
    ///
    /// Any type implementing [`HttpClient`] (including [`Arc<T>`], `&T`,
    /// `reqwest::Client` with the `reqwest` feature, or
    /// `hyper_util::client::legacy::Client` with the `hyper-util` feature) can
    /// be passed here.
    #[must_use]
    pub fn with_http_client(http: H) -> Self {
        Self {
            base_url: None,
            inner: http,
        }
    }

    /// Constructs the [`GeocoderClient`] with the given ArcGIS API key or
    /// pre-acquired OAuth access token.
    #[must_use]
    pub fn build(self, token: impl Into<String>) -> GeocoderClient<H> {
        let base_url = self.resolved_base_url();
        GeocoderClient {
            base_url,
            auth: Auth::Static(Arc::from(token.into())),
            http: self.inner,
        }
    }

    /// Constructs the [`GeocoderClient`] using OAuth 2.0 client-credentials.
    ///
    /// The client will request an access token on first use and refresh it
    /// automatically before expiry.
    #[must_use]
    pub fn build_oauth(self, credentials: OAuthCredentials) -> GeocoderClient<H> {
        let base_url = self.resolved_base_url();
        let token_url = credentials
            .token_url
            .unwrap_or_else(|| DEFAULT_TOKEN_URL.to_owned());
        let state = OAuthState {
            client_id: credentials.client_id,
            client_secret: credentials.client_secret,
            token_url,
            cache: Mutex::new(None),
        };
        GeocoderClient {
            base_url,
            auth: Auth::OAuth(Arc::new(state)),
            http: self.inner,
        }
    }
}

// -- GeocoderClient ------------------------------------------------------------

/// Async client for the ArcGIS World Geocoding Service.
///
/// Holds a base URL, authentication state, and an HTTP transport implementing
/// [`HttpClient`] (defaulting to [`reqwest::Client`] when the `reqwest` feature
/// is enabled). Construct via [`GeocoderClient::with_token`],
/// [`GeocoderClient::with_oauth_credentials`], [`GeocoderClient::builder`], or
/// [`GeocoderClient::with_http_client`].
///
/// When constructed with OAuth client credentials the client manages the
/// access-token lifecycle automatically, requesting a new token on first use
/// and refreshing it before expiry.
///
/// Credentials are redacted from the [`Debug`] output to avoid leaking secrets
/// through logs.
#[cfg(feature = "reqwest")]
#[derive(Clone)]
pub struct GeocoderClient<H = reqwest::Client> {
    base_url: String,
    auth: Auth,
    http: H,
}

/// Async client for the ArcGIS World Geocoding Service.
///
/// Holds a base URL, authentication state, and an HTTP transport implementing
/// [`HttpClient`]. Construct via [`GeocoderClient::with_http_client`].
///
/// When constructed with OAuth client credentials the client manages the
/// access-token lifecycle automatically, requesting a new token on first use
/// and refreshing it before expiry.
///
/// Credentials are redacted from the [`Debug`] output to avoid leaking secrets
/// through logs.
#[cfg(not(feature = "reqwest"))]
#[derive(Clone)]
pub struct GeocoderClient<H> {
    base_url: String,
    auth: Auth,
    http: H,
}

impl<H: std::fmt::Debug> std::fmt::Debug for GeocoderClient<H> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let auth_kind = match &self.auth {
            Auth::Static(_) => "static",
            Auth::OAuth(_) => "oauth-client-credentials",
        };
        f.debug_struct("GeocoderClient")
            .field("base_url", &self.base_url)
            .field("auth", &auth_kind)
            .field("http", &self.http)
            .finish()
    }
}

#[cfg(feature = "reqwest")]
impl GeocoderClient<reqwest::Client> {
    // -- Constructors ----------------------------------------------------------

    /// Returns a [`ClientBuilder`] for advanced configuration (e.g. custom base
    /// URL, TLS options). See [`ClientBuilder`] for a full usage example.
    #[must_use]
    pub fn builder() -> ClientBuilder {
        ClientBuilder::new()
    }

    /// Constructs a client using the standard ArcGIS endpoint with a static
    /// API key or pre-acquired OAuth access token.
    ///
    /// For automatic OAuth token management see
    /// [`GeocoderClient::with_oauth_credentials`]. To bring your own HTTP
    /// client, use [`GeocoderClient::with_http_client`].
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be built.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[tokio::main]
    /// # async fn main() -> arcgis_geocoder::Result<()> {
    /// let client = arcgis_geocoder::GeocoderClient::with_token("my-api-key")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_token(token: impl Into<String>) -> Result<Self> {
        Self::builder().build(token)
    }

    /// Constructs a client using OAuth 2.0 client-credentials. The client
    /// requests an access token on first use and refreshes it automatically.
    ///
    /// To bring your own HTTP client, use [`GeocoderClient::with_http_client`].
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be built.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[tokio::main]
    /// # async fn main() -> arcgis_geocoder::Result<()> {
    /// use arcgis_geocoder::{GeocoderClient, OAuthCredentials};
    /// let creds = OAuthCredentials::new(
    ///     std::env::var("ARCGIS_CLIENT_ID").unwrap(),
    ///     std::env::var("ARCGIS_CLIENT_SECRET").unwrap(),
    /// );
    /// let client = GeocoderClient::with_oauth_credentials(creds)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn with_oauth_credentials(credentials: OAuthCredentials) -> Result<Self> {
        Self::builder().build_oauth(credentials)
    }
}

impl<H: HttpClient> GeocoderClient<H> {
    /// Returns a [`ClientBuilder`] backed by a caller-supplied [`HttpClient`].
    ///
    /// Use this to reuse an existing HTTP client (e.g. a custom `hyper` /
    /// `hyper-util` client or middleware wrapper) with its existing TLS
    /// configuration and connection pool.
    #[must_use]
    pub fn with_http_client(http: H) -> ClientBuilder<H> {
        ClientBuilder::with_http_client(http)
    }

    /// Returns a reference to the underlying [`HttpClient`].
    #[must_use]
    pub fn http_client(&self) -> &H {
        &self.http
    }

    /// Consumes the client and returns the underlying [`HttpClient`].
    #[must_use]
    pub fn into_http_client(self) -> H {
        self.http
    }

    /// Returns a currently-valid access token, refreshing via the OAuth token
    /// endpoint when necessary. For static tokens this simply returns a clone.
    ///
    /// # Errors
    ///
    /// Returns an error if a token refresh request fails.
    pub async fn access_token(&self) -> Result<Arc<str>> {
        self.auth.token(&self.http).await
    }

    /// Clears the cached OAuth token only if it still matches `failed_token`.
    ///
    /// Prevents concurrent callers that all failed with the same stale token
    /// from clobbering a newer token already refreshed by another task.
    async fn invalidate_token_if_matches(&self, failed_token: &str) {
        if let Auth::OAuth(state) = &self.auth {
            let mut guard = state.cache.lock().await;
            if guard
                .as_ref()
                .is_some_and(|cached| cached.access_token.as_ref() == failed_token)
            {
                *guard = None;
            }
        }
    }

    /// Test-only helper to force a token refresh on the next request.
    #[cfg(all(test, feature = "reqwest"))]
    async fn force_token_refresh(&self) {
        if let Auth::OAuth(state) = &self.auth {
            *state.cache.lock().await = None;
        }
    }

    /// Calls `build_req` to produce a fully-configured [`HttpRequest`] for the
    /// given access token, sends it, and on a `498`/`499` (invalid/expired
    /// token) response from an OAuth-managed client, invalidates the cached
    /// token (if still matching the rejected one) and retries once.
    async fn send_with_auth_retry<'a, B, T>(&'a self, build_req: B) -> Result<T>
    where
        B: Fn(&str) -> HttpRequest<'a, H>,
        T: for<'de> Deserialize<'de>,
    {
        let token = self.access_token().await?;
        let result = build_req(&token).send_json::<T>().await;
        match result {
            Err(Error::Api {
                code: 498 | 499, ..
            }) if matches!(self.auth, Auth::OAuth(_)) => {
                self.invalidate_token_if_matches(&token).await;
                let token = self.access_token().await?;
                build_req(&token).send_json::<T>().await
            }
            other => other,
        }
    }

    // -- findAddressCandidates -------------------------------------------------

    /// Forward-geocodes address text, returning one or more candidates with
    /// locations and match scores.
    ///
    /// Set [`FindAddressCandidatesParams::for_storage`] to `true` when the
    /// results will be persisted; omitting it for stored results violates the
    /// ArcGIS Terms of Use.
    ///
    /// To resolve a [`Suggestion`] from [`suggest`](Self::suggest), set
    /// [`FindAddressCandidatesParams::magic_key`] to the suggestion's
    /// `magic_key` and pass the same partial text via
    /// [`FindAddressCandidatesParams::single_line`]; the API requires both.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the API returns an error.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[cfg(feature = "reqwest")]
    /// # async fn example() -> arcgis_geocoder::Result<()> {
    /// let client = arcgis_geocoder::GeocoderClient::with_token("my-api-key")?;
    /// let params = arcgis_geocoder::FindAddressCandidatesParams {
    ///     single_line: Some("1600 Pennsylvania Ave NW, DC".to_owned()),
    ///     out_fields: Some("*".to_owned()),
    ///     ..Default::default()
    /// };
    /// let resp = client.find_address_candidates(&params).await?;
    /// for c in &resp.candidates {
    ///     println!("{}: {}", c.address, c.score);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn find_address_candidates(
        &self,
        params: &FindAddressCandidatesParams,
    ) -> Result<FindAddressCandidatesResponse> {
        let url = format!("{}/findAddressCandidates", self.base_url);

        let mut q: Vec<(&str, Cow<str>)> = vec![("f", "json".into())];

        push_param!(q, str, "singleLine", params.single_line);
        push_param!(q, str, "address", params.address);
        push_param!(q, str, "address2", params.address2);
        push_param!(q, str, "address3", params.address3);
        push_param!(q, str, "neighborhood", params.neighborhood);
        push_param!(q, str, "city", params.city);
        push_param!(q, str, "subregion", params.subregion);
        push_param!(q, str, "region", params.region);
        push_param!(q, str, "postal", params.postal);
        push_param!(q, str, "postalExt", params.postal_ext);
        push_param!(q, str, "countryCode", params.country_code);
        push_param!(q, str, "category", params.category);
        push_param!(q, str, "outFields", params.out_fields);
        push_param!(q, num, "outSR", params.out_sr);
        push_param!(q, num, "maxLocations", params.max_locations);
        push_param!(q, str, "searchExtent", params.search_extent);
        push_param!(q, str, "location", params.location);
        push_param!(q, str, "langCode", params.lang_code);
        push_param!(q, str, "locationType", params.location_type);
        push_param!(q, str, "sourceCountry", params.source_country);
        push_param!(
            q,
            str,
            "preferredLabelValues",
            params.preferred_label_values
        );
        push_param!(q, bool, "matchOutOfRange", params.match_out_of_range);
        push_param!(q, bool, "forStorage", params.for_storage);
        push_param!(
            q,
            bool,
            "comprehensiveZoneMatch",
            params.comprehensive_zone_match
        );
        push_param!(
            q,
            bool,
            "returnMatchNarrative",
            params.return_match_narrative
        );
        push_param!(
            q,
            bool,
            "returnPrimaryMatchID",
            params.return_primary_match_id
        );
        push_param!(
            q,
            str,
            "excludeIntersectionType",
            params.exclude_intersection_type
        );
        push_param!(q, str, "matchID", params.match_id);
        push_param!(q, str, "searchWithin", params.search_within);
        push_param!(q, num, "start", params.start);
        push_param!(q, num, "num", params.num);
        push_param!(q, str, "magicKey", params.magic_key);

        self.send_with_auth_retry(|token| self.http.get(&url).query(&q).bearer_auth(token))
            .await
    }

    // -- reverseGeocode --------------------------------------------------------

    /// Reverse-geocodes a geographic point to the nearest address or place.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the API returns an error.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[cfg(feature = "reqwest")]
    /// # async fn example() -> arcgis_geocoder::Result<()> {
    /// let client = arcgis_geocoder::GeocoderClient::with_token("my-api-key")?;
    /// let params = arcgis_geocoder::ReverseGeocodeParams::from_lon_lat(-77.036556, 38.897663)?;
    /// let resp = client.reverse_geocode(&params).await?;
    /// println!("{:?}", resp.address.get("LongLabel"));
    /// # Ok(())
    /// # }
    /// ```
    pub async fn reverse_geocode(
        &self,
        params: &ReverseGeocodeParams,
    ) -> Result<ReverseGeocodeResponse> {
        let url = format!("{}/reverseGeocode", self.base_url);

        let mut q: Vec<(&str, Cow<str>)> = vec![
            ("f", "json".into()),
            ("location", Cow::Borrowed(&params.location)),
        ];

        push_param!(q, str, "featureTypes", params.feature_types);
        push_param!(q, str, "locationType", params.location_type);
        push_param!(q, str, "langCode", params.lang_code);
        push_param!(q, bool, "returnIntersection", params.return_intersection);
        push_param!(q, bool, "forStorage", params.for_storage);
        push_param!(q, num, "outSR", params.out_sr);
        push_param!(
            q,
            str,
            "preferredLabelValues",
            params.preferred_label_values
        );
        push_param!(q, str, "outFields", params.out_fields);
        push_param!(q, bool, "returnInputLocation", params.return_input_location);

        self.send_with_auth_retry(|token| self.http.get(&url).query(&q).bearer_auth(token))
            .await
    }

    // -- suggest ---------------------------------------------------------------

    /// Returns up to 15 autosuggest candidates (default 5) for partial address
    /// or place-name text.
    ///
    /// Pass the returned [`Suggestion::magic_key`] to
    /// [`find_address_candidates`](Self::find_address_candidates) to resolve
    /// the full address and location.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the API returns an error.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[cfg(feature = "reqwest")]
    /// # async fn example() -> arcgis_geocoder::Result<()> {
    /// let client = arcgis_geocoder::GeocoderClient::with_token("my-api-key")?;
    /// let params = arcgis_geocoder::SuggestParams::new("1600 Penn");
    /// let resp = client.suggest(&params).await?;
    /// for s in &resp.suggestions {
    ///     println!("{} (key: {})", s.text, s.magic_key);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn suggest(&self, params: &SuggestParams) -> Result<SuggestResponse> {
        let url = format!("{}/suggest", self.base_url);

        let mut q: Vec<(&str, Cow<str>)> =
            vec![("f", "json".into()), ("text", Cow::Borrowed(&params.text))];

        push_param!(q, str, "location", params.location);
        push_param!(q, str, "searchExtent", params.search_extent);
        push_param!(q, str, "category", params.category);
        push_param!(q, str, "countryCode", params.country_code);
        push_param!(q, num, "maxSuggestions", params.max_suggestions);
        push_param!(q, str, "sourceCountry", params.source_country);
        push_param!(
            q,
            str,
            "preferredLabelValues",
            params.preferred_label_values
        );
        push_param!(q, bool, "returnCollections", params.return_collections);
        push_param!(q, bool, "partialHouseNumber", params.partial_house_number);
        push_param!(q, bool, "partialSubaddress", params.partial_subaddress);
        push_param!(q, bool, "subaddressSummary", params.subaddress_summary);
        push_param!(
            q,
            bool,
            "subaddressAfterBaseAddress",
            params.subaddress_after_base_address
        );

        self.send_with_auth_retry(|token| self.http.get(&url).query(&q).bearer_auth(token))
            .await
    }

    // -- geocodeAddresses ------------------------------------------------------

    /// Geocodes a batch of addresses in a single POST request.
    ///
    /// Suitable for small-to-medium batches (up to ~1 000 records). Always
    /// billed as stored geocodes; requires a token with the
    /// `premium:user:geocode:stored` privilege.
    ///
    /// The [`GeocodeLocation::result_id`] in each response matches the
    /// `objectid` attribute of the corresponding input [`AddressRecord`].
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the API returns an error.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # #[cfg(feature = "reqwest")]
    /// # async fn example() -> arcgis_geocoder::Result<()> {
    /// use arcgis_geocoder::{AddressRecord, AddressRecordSet, GeocodeAddressesParams, GeocoderClient};
    /// let client = GeocoderClient::with_token("my-api-key")?;
    /// let params = GeocodeAddressesParams {
    ///     addresses: AddressRecordSet::from_records([
    ///         AddressRecord::single_line(1, "380 New York St, Redlands, CA"),
    ///         AddressRecord::single_line(2, "1 World Way, Los Angeles, CA"),
    ///     ]),
    ///     ..Default::default()
    /// };
    /// let resp = client.geocode_addresses(&params).await?;
    /// println!("{} locations returned", resp.locations.len());
    /// # Ok(())
    /// # }
    /// ```
    #[allow(clippy::missing_panics_doc)] // Only panics if the JSON backend produces non-UTF-8.
    pub async fn geocode_addresses(
        &self,
        params: &GeocodeAddressesParams,
    ) -> Result<GeocodeAddressesResponse> {
        let url = format!("{}/geocodeAddresses", self.base_url);

        let addresses_bytes = json::to_vec(&params.addresses).map_err(Error::Json)?;
        let addresses_str =
            String::from_utf8(addresses_bytes).expect("JSON serialization always produces UTF-8");

        let mut form: Vec<(&str, Cow<str>)> = vec![
            ("f", "json".into()),
            ("addresses", Cow::Owned(addresses_str)),
        ];

        push_param!(form, str, "sourceCountry", params.source_country);
        push_param!(form, str, "searchExtent", params.search_extent);
        push_param!(form, str, "locationType", params.location_type);
        push_param!(form, str, "category", params.category);
        push_param!(form, str, "langCode", params.lang_code);
        push_param!(form, str, "outFields", params.out_fields);
        push_param!(form, num, "outSR", params.out_sr);
        push_param!(form, bool, "matchOutOfRange", params.match_out_of_range);
        push_param!(
            form,
            str,
            "preferredLabelValues",
            params.preferred_label_values
        );
        push_param!(
            form,
            bool,
            "comprehensiveZoneMatch",
            params.comprehensive_zone_match
        );
        push_param!(
            form,
            bool,
            "returnMatchNarrative",
            params.return_match_narrative
        );
        push_param!(
            form,
            str,
            "excludeIntersectionType",
            params.exclude_intersection_type
        );

        self.send_with_auth_retry(|token| self.http.post(&url).form(&form).bearer_auth(token))
            .await
    }
}

// -- Tests ---------------------------------------------------------------------

#[cfg(all(test, feature = "reqwest"))]
mod tests {
    use std::collections::HashMap;

    use serde::Serialize;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    use super::*;

    const TOKEN: &str = "test-token-abc";

    fn make_client(base_url: impl Into<String>) -> GeocoderClient {
        GeocoderClient::builder()
            .base_url(base_url)
            .build(TOKEN)
            .unwrap()
    }

    // -- find_address_candidates -----------------------------------------------

    /// GET /findAddressCandidates?f=json&token=...&singleLine=...
    /// Returns a list of address candidates.
    #[tokio::test]
    async fn find_address_candidates_returns_candidates() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(query_param("f", "json"))
            .and(header("authorization", &*format!("Bearer {TOKEN}")))
            .and(query_param("singleLine", "1600 Pennsylvania Ave NW, DC"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "spatialReference": { "wkid": 4326, "latestWkid": 4326 },
                "candidates": [
                    {
                        "address": "1600 Pennsylvania Ave NW, Washington, DC 20500",
                        "location": { "x": -77.036_556, "y": 38.897_663 },
                        "score": 100.0,
                        "attributes": {}
                    },
                    {
                        "address": "1600 Pennsylvania Ave NW, Washington, DC 20006",
                        "location": { "x": -77.040_123, "y": 38.895_000 },
                        "score": 92.5,
                        "attributes": {}
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("1600 Pennsylvania Ave NW, DC".to_owned()),
            ..Default::default()
        };

        let resp = client.find_address_candidates(&params).await.unwrap();

        assert_eq!(resp.candidates.len(), 2);
        assert_eq!(
            resp.candidates[0].address,
            "1600 Pennsylvania Ave NW, Washington, DC 20500"
        );
        assert!((resp.candidates[0].location.x - (-77.036_556)).abs() < 1e-6);
        assert!((resp.candidates[0].location.y - 38.897_663).abs() < 1e-6);
        assert!((resp.candidates[0].score - 100.0).abs() < 1e-6);
        assert!(resp.candidates[1].score < resp.candidates[0].score);
    }

    /// Multi-field address components are forwarded as separate query params.
    #[tokio::test]
    async fn find_address_candidates_multi_field_params() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(query_param("address", "1600 Pennsylvania Ave NW"))
            .and(query_param("city", "Washington"))
            .and(query_param("region", "DC"))
            .and(query_param("postal", "20500"))
            .and(query_param("countryCode", "USA"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [
                    {
                        "address": "1600 Pennsylvania Ave NW, Washington, DC 20500",
                        "location": { "x": -77.036_556, "y": 38.897_663 },
                        "score": 100.0,
                        "attributes": {}
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = FindAddressCandidatesParams {
            address: Some("1600 Pennsylvania Ave NW".to_owned()),
            city: Some("Washington".to_owned()),
            region: Some("DC".to_owned()),
            postal: Some("20500".to_owned()),
            country_code: Some("USA".to_owned()),
            ..Default::default()
        };

        let resp = client.find_address_candidates(&params).await.unwrap();
        assert_eq!(resp.candidates.len(), 1);
    }

    /// outFields, searchExtent, location, langCode, forStorage, searchWithin,
    /// and magicKey are all forwarded when set.
    #[tokio::test]
    async fn find_address_candidates_optional_params_forwarded() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(query_param("outFields", "*"))
            .and(query_param("searchExtent", "-80,35,-70,45"))
            .and(query_param("location", "-77.0,38.9"))
            .and(query_param("langCode", "en"))
            .and(query_param("forStorage", "true"))
            .and(query_param("searchWithin", "POI"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": []
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("coffee".to_owned()),
            out_fields: Some("*".to_owned()),
            search_extent: Some("-80,35,-70,45".to_owned()),
            location: Some("-77.0,38.9".to_owned()),
            lang_code: Some("en".to_owned()),
            for_storage: Some(true),
            search_within: Some("POI".to_owned()),
            ..Default::default()
        };

        let resp = client.find_address_candidates(&params).await.unwrap();
        assert_eq!(resp.candidates.len(), 0);
    }

    #[tokio::test]
    async fn search_within_pagination_preserves_next_start() {
        let server = MockServer::start().await;
        for (start, next_start) in [(1, 2), (2, -1)] {
            Mock::given(method("GET"))
                .and(path("/findAddressCandidates"))
                .and(query_param("searchWithin", "POI"))
                .and(query_param("start", start.to_string()))
                .and(query_param("num", "1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "total": 2,
                    "start": start,
                    "num": 1,
                    "nextStart": next_start,
                    "candidates": []
                })))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = make_client(server.uri());
        let mut params = FindAddressCandidatesParams {
            search_within: Some("POI".into()),
            start: Some(1),
            num: Some(1),
            ..Default::default()
        };
        let first = client.find_address_candidates(&params).await.unwrap();
        assert_eq!(
            (first.total, first.start, first.num),
            (Some(2), Some(1), Some(1))
        );
        assert_eq!(first.next_start, Some(2));

        params.start = Some(u32::try_from(first.next_start.unwrap()).unwrap());
        let last = client.find_address_candidates(&params).await.unwrap();
        assert_eq!(last.next_start, Some(-1));
    }

    /// A `magic_key` from a prior suggest call is forwarded to resolve the suggestion.
    #[tokio::test]
    async fn find_address_candidates_with_magic_key() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(query_param("magicKey", "dHA9MCNsb2M9MA=="))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [
                    {
                        "address": "New York, NY, USA",
                        "location": { "x": -74.0060, "y": 40.7128 },
                        "score": 100.0,
                        "attributes": {}
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("New Y".to_owned()),
            magic_key: Some("dHA9MCNsb2M9MA==".to_owned()),
            ..Default::default()
        };

        let resp = client.find_address_candidates(&params).await.unwrap();
        assert_eq!(resp.candidates[0].address, "New York, NY, USA");
    }

    /// An ArcGIS error response surfaces as `Error::Api`.
    #[tokio::test]
    async fn find_address_candidates_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 498,
                    "message": "Invalid token.",
                    "details": []
                }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("anything".to_owned()),
            ..Default::default()
        };

        let err = client.find_address_candidates(&params).await.unwrap_err();
        match err {
            Error::Api { code, .. } => assert_eq!(code, 498),
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    // -- reverse_geocode -------------------------------------------------------

    /// GET /reverseGeocode?f=json&token=...&location=...
    /// Returns an address for the given location.
    #[tokio::test]
    async fn reverse_geocode_returns_address() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/reverseGeocode"))
            .and(query_param("f", "json"))
            .and(header("authorization", &*format!("Bearer {TOKEN}")))
            .and(query_param(
                "location",
                r#"{"x":-77.036556,"y":38.897663,"spatialReference":{"wkid":4326}}"#,
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "address": {
                    "AddNum": "1600",
                    "Street": "Pennsylvania Ave NW",
                    "City": "Washington",
                    "Region": "District of Columbia",
                    "Postal": "20500",
                    "CountryCode": "USA",
                    "LongLabel": "1600 Pennsylvania Ave NW, Washington, DC 20500, USA"
                },
                "location": { "x": -77.036_556, "y": 38.897_663 }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = ReverseGeocodeParams::from_lon_lat(-77.036_556, 38.897_663).unwrap();

        let resp = client.reverse_geocode(&params).await.unwrap();

        assert!(resp.address.contains_key("LongLabel"));
        assert!(resp.address.contains_key("City"));
        assert!((resp.location.x - (-77.036_556)).abs() < 1e-6);
    }

    /// Optional reverse geocode params are forwarded when set.
    #[tokio::test]
    async fn reverse_geocode_optional_params_forwarded() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/reverseGeocode"))
            .and(query_param("featureTypes", "StreetAddress"))
            .and(query_param("locationType", "rooftop"))
            .and(query_param("returnIntersection", "false"))
            .and(query_param("langCode", "en"))
            .and(query_param("forStorage", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "address": { "LongLabel": "Test St, City, ST 12345" },
                "location": { "x": -100.0, "y": 40.0 }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = ReverseGeocodeParams {
            location: "-100.0,40.0".to_owned(),
            feature_types: Some("StreetAddress".to_owned()),
            location_type: Some("rooftop".to_owned()),
            return_intersection: Some(false),
            lang_code: Some("en".to_owned()),
            for_storage: Some(false),
            ..Default::default()
        };

        let resp = client.reverse_geocode(&params).await.unwrap();
        assert!(resp.address.contains_key("LongLabel"));
    }

    /// An ArcGIS error from `reverse_geocode` surfaces as `Error::Api`.
    #[tokio::test]
    async fn reverse_geocode_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/reverseGeocode"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 400,
                    "message": "Unable to find address for the given location.",
                    "details": []
                }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = ReverseGeocodeParams::new("0.0,0.0");

        let err = client.reverse_geocode(&params).await.unwrap_err();
        match err {
            Error::Api { code, .. } => assert_eq!(code, 400),
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    // -- suggest ---------------------------------------------------------------

    /// GET /suggest?f=json&token=...&text=...
    /// Returns up to 5 suggestions.
    #[tokio::test]
    async fn suggest_returns_suggestions() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(query_param("f", "json"))
            .and(header("authorization", &*format!("Bearer {TOKEN}")))
            .and(query_param("text", "New Y"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": [
                    {
                        "text": "New York, NY, USA",
                        "magicKey": "dHA9MCNsb2M9MA==",
                        "isCollection": false
                    },
                    {
                        "text": "New York Mills, MN, USA",
                        "magicKey": "dHA9MCNsb2M9MQ==",
                        "isCollection": false
                    },
                    {
                        "text": "New York Ave NW, Washington, DC, USA",
                        "magicKey": "dHA9MCNsb2M9Mg==",
                        "isCollection": false
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = SuggestParams::new("New Y");

        let resp = client.suggest(&params).await.unwrap();

        assert_eq!(resp.suggestions.len(), 3);
        assert_eq!(resp.suggestions[0].text, "New York, NY, USA");
        assert_eq!(resp.suggestions[0].magic_key, "dHA9MCNsb2M9MA==");
        assert!(!resp.suggestions[0].is_collection);
    }

    /// Optional suggest params are forwarded when set.
    #[tokio::test]
    async fn suggest_optional_params_forwarded() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(query_param("location", "-77.0,38.9"))
            .and(query_param("searchExtent", "-80,35,-70,45"))
            .and(query_param("category", "City"))
            .and(query_param("countryCode", "USA"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": []
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = SuggestParams {
            text: "New Y".to_owned(),
            location: Some("-77.0,38.9".to_owned()),
            search_extent: Some("-80,35,-70,45".to_owned()),
            category: Some("City".to_owned()),
            country_code: Some("USA".to_owned()),
            ..Default::default()
        };

        let resp = client.suggest(&params).await.unwrap();
        assert_eq!(resp.suggestions.len(), 0);
    }

    /// isCollection is correctly deserialized when true.
    #[tokio::test]
    async fn suggest_is_collection_true() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": [
                    {
                        "text": "Starbucks",
                        "magicKey": "abc",
                        "isCollection": true
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = SuggestParams::new("Star");

        let resp = client.suggest(&params).await.unwrap();
        assert!(resp.suggestions[0].is_collection);
    }

    /// An ArcGIS error from suggest surfaces as `Error::Api`.
    #[tokio::test]
    async fn suggest_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 403,
                    "message": "Token does not have the required scope.",
                    "details": []
                }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = SuggestParams::new("anything");

        let err = client.suggest(&params).await.unwrap_err();
        match err {
            Error::Api { code, .. } => assert_eq!(code, 403),
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    // -- geocode_addresses -----------------------------------------------------

    fn to_json_value<T: Serialize>(value: &T) -> JsonValue {
        let bytes = json::to_vec(value).unwrap();
        json::from_slice(&bytes).unwrap()
    }

    fn make_address_record(objectid: i64, address: &str) -> AddressRecord {
        let mut attrs = HashMap::new();
        attrs.insert("OBJECTID".to_owned(), to_json_value(&objectid));
        attrs.insert("SingleLine".to_owned(), to_json_value(&address));
        AddressRecord { attributes: attrs }
    }

    /// POST /geocodeAddresses with a form body containing `addresses` as JSON string.
    /// Returns a list of geocoded locations.
    #[tokio::test]
    async fn geocode_addresses_returns_locations() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/geocodeAddresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "spatialReference": { "wkid": 4326, "latestWkid": 4326 },
                "locations": [
                    {
                        "address": "380 New York St, Redlands, CA 92373",
                        "location": { "x": -117.195, "y": 34.056 },
                        "score": 100.0,
                        "attributes": { "ResultID": 1 }
                    },
                    {
                        "address": "1 World Way, Los Angeles, CA 90045",
                        "location": { "x": -118.408, "y": 33.944 },
                        "score": 98.5,
                        "attributes": { "ResultID": 2 }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = GeocodeAddressesParams {
            addresses: AddressRecordSet {
                records: vec![
                    make_address_record(1, "380 New York St, Redlands, CA"),
                    make_address_record(2, "1 World Way, Los Angeles, CA"),
                ],
            },
            ..Default::default()
        };

        let resp = client.geocode_addresses(&params).await.unwrap();

        assert_eq!(resp.locations.len(), 2);
        assert_eq!(resp.locations[0].result_id, 1);
        assert_eq!(
            resp.locations[0].address,
            "380 New York St, Redlands, CA 92373"
        );
        assert!((resp.locations[0].score - 100.0).abs() < 1e-6);
        assert!(resp.locations[0].location.is_some());
        assert_eq!(resp.locations[1].result_id, 2);
        assert_eq!(resp.spatial_reference.unwrap().wkid, 4326);
    }

    /// Single-record batch.
    #[tokio::test]
    async fn geocode_addresses_single_record() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/geocodeAddresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "spatialReference": { "wkid": 4326, "latestWkid": 4326 },
                "locations": [
                    {
                        "address": "Buckingham Palace, London, UK",
                        "location": { "x": -0.1419, "y": 51.5014 },
                        "score": 95.0,
                        "attributes": { "ResultID": 42 }
                    }
                ]
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = GeocodeAddressesParams {
            addresses: AddressRecordSet {
                records: vec![make_address_record(42, "Buckingham Palace")],
            },
            ..Default::default()
        };

        let resp = client.geocode_addresses(&params).await.unwrap();
        assert_eq!(resp.locations.len(), 1);
        assert_eq!(resp.locations[0].result_id, 42);
    }

    /// Optional geocodeAddresses params are included in the form body.
    /// We verify the endpoint is called with POST (body inspection is handled
    /// by the service; wiremock confirms the right path and method).
    #[tokio::test]
    async fn geocode_addresses_optional_params() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/geocodeAddresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "spatialReference": { "wkid": 4326, "latestWkid": 4326 },
                "locations": []
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = GeocodeAddressesParams {
            addresses: AddressRecordSet {
                records: vec![make_address_record(1, "Test St")],
            },
            search_extent: Some("-80,35,-70,45".to_owned()),
            location_type: Some("rooftop".to_owned()),
            category: Some("Address".to_owned()),
            source_country: Some("USA".to_owned()),
            lang_code: Some("en".to_owned()),
            out_fields: Some("*".to_owned()),
            ..Default::default()
        };

        let resp = client.geocode_addresses(&params).await.unwrap();
        assert_eq!(resp.locations.len(), 0);
    }

    /// An ArcGIS error from `geocode_addresses` surfaces as `Error::Api`.
    #[tokio::test]
    async fn geocode_addresses_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/geocodeAddresses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 498,
                    "message": "Invalid token.",
                    "details": []
                }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = GeocodeAddressesParams {
            addresses: AddressRecordSet {
                records: vec![make_address_record(1, "Test")],
            },
            ..Default::default()
        };

        let err = client.geocode_addresses(&params).await.unwrap_err();
        match err {
            Error::Api { code, .. } => assert_eq!(code, 498),
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    // -- ClientBuilder ---------------------------------------------------------

    #[tokio::test]
    async fn client_builder_custom_base_url_is_used() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": []
            })))
            .mount(&server)
            .await;

        // Build with custom base URL pointing at the mock server.
        let client = GeocoderClient::builder()
            .base_url(server.uri())
            .build(TOKEN)
            .unwrap();

        let resp = client.suggest(&SuggestParams::new("test")).await.unwrap();
        assert_eq!(resp.suggestions.len(), 0);
    }

    /// `with_token()` shortcut uses the default ArcGIS base URL
    /// (we cannot test the actual URL here, but we verify it constructs without error).
    #[test]
    fn with_token_constructs_without_error() {
        let client = GeocoderClient::with_token("some-token");
        assert!(client.is_ok());
    }

    // -- Send + Sync (C-SEND-SYNC) ---------------------------------------------

    #[test]
    fn geocoder_client_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<GeocoderClient>();
    }

    #[test]
    fn geocoder_client_is_sync() {
        fn assert_sync<T: Sync>() {}
        assert_sync::<GeocoderClient>();
    }

    #[test]
    fn error_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Error>();
    }

    // -- Error cases -----------------------------------------------------------

    /// HTTP-level errors (non-200 that reqwest propagates) surface as `Error::Http`.
    /// Wiremock always returns a response, so we test with a malformed JSON body
    /// to get a `Error::Json` instead.
    #[tokio::test]
    async fn malformed_json_response_is_json_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(ResponseTemplate::new(200).set_body_string("this is not json"))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let err = client
            .suggest(&SuggestParams::new("test"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Json(_)));
    }

    /// Error code 499 (token expired) surfaces correctly.
    #[tokio::test]
    async fn token_expired_error_code() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 499,
                    "message": "Token expired.",
                    "details": []
                }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("test".to_owned()),
            ..Default::default()
        };

        let err = client.find_address_candidates(&params).await.unwrap_err();
        match err {
            Error::Api { code, message, .. } => {
                assert_eq!(code, 499);
                assert!(message.contains("expired"));
            }
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    // -- OAuth client-credentials flow -----------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::matchers::body_string_contains;

    fn make_oauth_client(server_uri: &str) -> GeocoderClient {
        let creds = OAuthCredentials::new("test-client-id", "test-client-secret")
            .with_token_url(format!("{server_uri}/sharing/rest/oauth2/token"));
        GeocoderClient::builder()
            .base_url(server_uri)
            .build_oauth(creds)
            .unwrap()
    }

    /// On first request, the client posts to the OAuth token endpoint and
    /// then uses the returned `access_token` in the geocode call.
    #[tokio::test]
    async fn oauth_acquires_token_then_uses_it() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .and(body_string_contains("grant_type=client_credentials"))
            .and(body_string_contains("client_id=test-client-id"))
            .and(body_string_contains("client_secret=test-client-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "oauth-issued-token",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(header("authorization", "Bearer oauth-issued-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": []
            })))
            .mount(&server)
            .await;

        let client = make_oauth_client(&server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("anything".to_owned()),
            ..Default::default()
        };
        let resp = client.find_address_candidates(&params).await.unwrap();
        assert_eq!(resp.candidates.len(), 0);
    }

    /// Subsequent requests reuse the cached access token (only one call to
    /// the token endpoint for two geocode requests).
    #[tokio::test]
    async fn oauth_caches_token_across_requests() {
        let server = MockServer::start().await;
        let token_calls = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&token_calls);
        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(move |_: &wiremock::Request| {
                counter.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "cached-token",
                    "expires_in": 3600
                }))
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(header("authorization", "Bearer cached-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": []
            })))
            .mount(&server)
            .await;

        let client = make_oauth_client(&server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("a".to_owned()),
            ..Default::default()
        };
        client.find_address_candidates(&params).await.unwrap();
        client.find_address_candidates(&params).await.unwrap();
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    }

    /// After forcing the cached token to expire the client refreshes via the
    /// token endpoint on the next request.
    #[tokio::test]
    async fn oauth_refreshes_expired_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh-token",
                "expires_in": 3600
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": []
            })))
            .mount(&server)
            .await;

        let client = make_oauth_client(&server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("a".to_owned()),
            ..Default::default()
        };
        client.find_address_candidates(&params).await.unwrap();
        client.force_token_refresh().await;
        client.find_address_candidates(&params).await.unwrap();

        let received = server.received_requests().await.unwrap();
        let token_calls = received
            .iter()
            .filter(|r| r.url.path() == "/sharing/rest/oauth2/token")
            .count();
        assert_eq!(token_calls, 2);
    }

    /// On `498` (invalid token) from a geocode call, an OAuth client
    /// invalidates the cached token, fetches a new one, and retries once.
    #[tokio::test]
    async fn oauth_retries_once_on_invalid_token() {
        let server = MockServer::start().await;
        let token_calls = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&token_calls);
        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let access = if n == 0 { "stale-token" } else { "fresh-token" };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": access,
                    "expires_in": 3600
                }))
            })
            .mount(&server)
            .await;

        // First geocode call (with stale token) returns API error 498.
        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(header("authorization", "Bearer stale-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": { "code": 498, "message": "Invalid token.", "details": [] }
            })))
            .mount(&server)
            .await;

        // Retry with the refreshed token succeeds.
        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(header("authorization", "Bearer fresh-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": []
            })))
            .mount(&server)
            .await;

        let client = make_oauth_client(&server.uri());
        let resp = client
            .find_address_candidates(&FindAddressCandidatesParams {
                single_line: Some("a".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(resp.candidates.len(), 0);
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    }

    /// A static-token client surfaces `498` directly without retrying (no
    /// way to refresh a user-supplied static token).
    #[tokio::test]
    async fn static_token_does_not_retry_on_invalid_token() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&calls);
        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .respond_with(move |_: &wiremock::Request| {
                counter.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "error": { "code": 498, "message": "Invalid token.", "details": [] }
                }))
            })
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let err = client
            .find_address_candidates(&FindAddressCandidatesParams {
                single_line: Some("a".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Api { code: 498, .. }));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// An error response from the token endpoint surfaces as `Error::Api`.
    #[tokio::test]
    async fn oauth_token_endpoint_error_surfaces() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 400,
                    "message": "Invalid client_id or client_secret.",
                    "details": []
                }
            })))
            .mount(&server)
            .await;

        let client = make_oauth_client(&server.uri());
        let params = FindAddressCandidatesParams {
            single_line: Some("a".to_owned()),
            ..Default::default()
        };
        let err = client.find_address_candidates(&params).await.unwrap_err();
        match err {
            Error::Api { code, .. } => assert_eq!(code, 400),
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    /// `access_token()` returns the static token unchanged when the client was
    /// constructed via `with_token`.
    #[tokio::test]
    async fn static_access_token_returns_configured_value() {
        let client = GeocoderClient::with_token("static-key").unwrap();
        assert_eq!(&*client.access_token().await.unwrap(), "static-key");
    }

    /// OAuth-spec error envelope (`{"error":"invalid_client",...}`) surfaces as
    /// [`Error::Api`].
    #[tokio::test]
    async fn oauth_spec_error_envelope_surfaces() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_client",
                "error_description": "Client authentication failed"
            })))
            .mount(&server)
            .await;

        let client = make_oauth_client(&server.uri());
        let err = client.access_token().await.unwrap_err();
        match err {
            Error::Api { message, .. } => {
                assert!(message.contains("invalid_client"), "message: {message}");
                assert!(
                    message.contains("Client authentication failed"),
                    "message: {message}"
                );
            }
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    /// `Debug` impl on `GeocoderClient` does not leak the static token.
    #[test]
    fn debug_redacts_static_token() {
        let client = GeocoderClient::with_token("supersecret-token").unwrap();
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("supersecret-token"),
            "static token leaked via Debug: {debug}"
        );
    }

    /// `Debug` impl on `OAuthCredentials` redacts both `client_id` and `client_secret`.
    #[test]
    fn debug_redacts_oauth_credentials() {
        let creds = OAuthCredentials::new("my-client-id", "my-client-secret");
        let debug = format!("{creds:?}");
        assert!(!debug.contains("my-client-id"), "client_id leaked: {debug}");
        assert!(
            !debug.contains("my-client-secret"),
            "client_secret leaked: {debug}"
        );
    }

    /// A 200 response with both `error` and result fields present is treated
    /// as an error (the API error wins).
    #[tokio::test]
    async fn hybrid_error_envelope_is_treated_as_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [],
                "error": { "code": 498, "message": "Invalid token.", "details": [] }
            })))
            .mount(&server)
            .await;

        let client = make_client(server.uri());
        let err = client
            .find_address_candidates(&FindAddressCandidatesParams {
                single_line: Some("x".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        match err {
            Error::Api { code, .. } => assert_eq!(code, 498),
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod http_client_tests {
    use std::error::Error as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;
    use http::{HeaderValue, Request, Response};
    use http_body_util::{BodyExt as _, Full};
    use hyper_util::{
        client::legacy::{Client as HyperLegacyClient, connect::HttpConnector},
        rt::TokioExecutor,
    };
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_string_contains, header, method, path, query_param},
    };

    use super::*;

    /// Example custom wrapper around `hyper_util::client::legacy::Client` that
    /// injects a custom header and counts requests.
    #[derive(Debug)]
    struct CustomHyperWrapper {
        inner: HyperLegacyClient<HttpConnector, Full<Bytes>>,
        request_count: AtomicUsize,
    }

    impl CustomHyperWrapper {
        fn new() -> Self {
            Self {
                inner: HyperLegacyClient::builder(TokioExecutor::new()).build_http(),
                request_count: AtomicUsize::new(0),
            }
        }
    }

    #[derive(Debug, thiserror::Error)]
    enum WrapperError {
        #[error("hyper error: {0}")]
        Hyper(#[from] hyper_util::client::legacy::Error),
        #[error("body error: {0}")]
        Body(String),
    }

    impl HttpClient for CustomHyperWrapper {
        type Error = WrapperError;

        async fn send(
            &self,
            mut request: Request<Bytes>,
        ) -> std::result::Result<Response<Bytes>, Self::Error> {
            self.request_count.fetch_add(1, Ordering::Relaxed);
            request
                .headers_mut()
                .insert("x-custom-wrapper", HeaderValue::from_static("enabled"));

            let resp = self.inner.request(request.map(Full::new)).await?;
            let (parts, body) = resp.into_parts();
            let bytes = body
                .collect()
                .await
                .map_err(|e| WrapperError::Body(e.to_string()))?
                .to_bytes();
            Ok(Response::from_parts(parts, bytes))
        }
    }

    /// A custom wrapper around `hyper_util::client::legacy::Client` shared via
    /// `Arc` works for GET query encoding, POST form bodies, and custom headers.
    #[tokio::test]
    async fn custom_hyper_wrapper_in_arc_executes_get_and_post() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/findAddressCandidates"))
            .and(header("authorization", "Bearer custom-token"))
            .and(header("x-custom-wrapper", "enabled"))
            .and(query_param("f", "json"))
            .and(query_param("singleLine", "1600 Pennsylvania Ave NW, DC"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [
                    {
                        "address": "1600 Pennsylvania Ave NW, Washington, DC 20500",
                        "location": { "x": -77.036_556, "y": 38.897_663 },
                        "score": 100.0,
                        "attributes": {}
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/geocodeAddresses"))
            .and(header("authorization", "Bearer custom-token"))
            .and(header("x-custom-wrapper", "enabled"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("f=json"))
            .and(body_string_contains("addresses="))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "spatialReference": { "wkid": 4326, "latestWkid": 4326 },
                "locations": [
                    {
                        "address": "380 New York St, Redlands, CA 92373",
                        "location": { "x": -117.195, "y": 34.056 },
                        "score": 100.0,
                        "attributes": { "ResultID": 1 }
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let shared = Arc::new(CustomHyperWrapper::new());
        let client = GeocoderClient::with_http_client(Arc::clone(&shared))
            .base_url(server.uri())
            .build("custom-token");

        let resp = client
            .find_address_candidates(&FindAddressCandidatesParams {
                single_line: Some("1600 Pennsylvania Ave NW, DC".to_owned()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(resp.candidates.len(), 1);

        let batch = client
            .geocode_addresses(&GeocodeAddressesParams {
                addresses: AddressRecordSet::from_records([AddressRecord::single_line(
                    1,
                    "380 New York St, Redlands, CA",
                )]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(batch.locations.len(), 1);
        assert_eq!(batch.locations[0].result_id, 1);
        assert_eq!(shared.request_count.load(Ordering::Relaxed), 2);
    }

    /// OAuth token acquisition, caching, and 498 retry work over a custom
    /// `HttpClient`.
    #[tokio::test]
    async fn custom_hyper_wrapper_oauth_and_retry_flow() {
        let server = MockServer::start().await;
        let token_calls = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&token_calls);
        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .and(header("x-custom-wrapper", "enabled"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("grant_type=client_credentials"))
            .and(body_string_contains("client_id=cid"))
            .and(body_string_contains("client_secret=csec"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let access = if n == 0 { "stale-tok" } else { "fresh-tok" };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": access,
                    "expires_in": 3600
                }))
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(header("authorization", "Bearer stale-tok"))
            .and(header("x-custom-wrapper", "enabled"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": { "code": 498, "message": "Invalid token.", "details": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(header("authorization", "Bearer fresh-tok"))
            .and(header("x-custom-wrapper", "enabled"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": [{ "text": "New York, NY", "magicKey": "mk1", "isCollection": false }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let creds = OAuthCredentials::new("cid", "csec")
            .with_token_url(format!("{}/sharing/rest/oauth2/token", server.uri()));
        let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
            .base_url(server.uri())
            .build_oauth(creds);

        let resp = client.suggest(&SuggestParams::new("New Y")).await.unwrap();
        assert_eq!(resp.suggestions.len(), 1);
        assert_eq!(resp.suggestions[0].magic_key, "mk1");
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
        // 2 token calls + 2 suggest calls = 4 total HTTP requests.
        assert_eq!(
            client.http_client().request_count.load(Ordering::Relaxed),
            4
        );
        let recovered = client.into_http_client();
        assert_eq!(recovered.request_count.load(Ordering::Relaxed), 4);
    }

    /// Errors returned by a custom `HttpClient` surface as `Error::Http` and
    /// preserve the original error as `Error::source()`.
    #[tokio::test]
    async fn custom_http_client_error_preserves_source() {
        #[derive(Debug, thiserror::Error)]
        #[error("synthetic transport failure")]
        struct FailingError;

        #[derive(Debug)]
        struct FailingClient;

        impl HttpClient for FailingClient {
            type Error = FailingError;

            fn send(
                &self,
                _request: Request<Bytes>,
            ) -> impl std::future::Future<
                Output = std::result::Result<Response<Bytes>, Self::Error>,
            > + Send {
                std::future::ready(Err(FailingError))
            }
        }

        let client = GeocoderClient::with_http_client(FailingClient)
            .base_url("http://127.0.0.1:1")
            .build("tok");

        let err = client.suggest(&SuggestParams::new("x")).await.unwrap_err();
        match &err {
            Error::Http(_) => {
                let src = err.source().expect("Error::Http should have a source");
                assert!(src.downcast_ref::<FailingError>().is_some());
            }
            other => panic!("expected Error::Http, got {other:?}"),
        }
    }

    /// Built-in `HttpClient` implementation for `hyper_util::client::legacy::Client`.
    #[cfg(feature = "hyper-util")]
    #[tokio::test]
    async fn hyper_util_legacy_client_works_directly() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(header("authorization", "Bearer hyper-token"))
            .and(query_param("f", "json"))
            .and(query_param("text", "Redlands"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": [
                    { "text": "Redlands, CA, USA", "magicKey": "mk-redlands", "isCollection": false }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let hyper_client: HyperLegacyClient<HttpConnector, Full<Bytes>> =
            HyperLegacyClient::builder(TokioExecutor::new()).build_http();

        let client = GeocoderClient::with_http_client(hyper_client)
            .base_url(server.uri())
            .build("hyper-token");

        let resp = client
            .suggest(&SuggestParams::new("Redlands"))
            .await
            .unwrap();
        assert_eq!(resp.suggestions.len(), 1);
        assert_eq!(resp.suggestions[0].text, "Redlands, CA, USA");
    }

    /// `ClientBuilder::http_client` swaps the transport while preserving `base_url`.
    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn builder_http_client_preserves_base_url() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(header("x-custom-wrapper", "enabled"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = GeocoderClient::builder()
            .base_url(server.uri())
            .http_client(CustomHyperWrapper::new())
            .build("tok");

        let resp = client.suggest(&SuggestParams::new("test")).await.unwrap();
        assert_eq!(resp.suggestions.len(), 0);
        assert_eq!(
            client.http_client().request_count.load(Ordering::Relaxed),
            1
        );
    }

    /// Trailing slashes on `base_url` are trimmed so request paths do not
    /// contain `//`.
    #[tokio::test]
    async fn base_url_trailing_slashes_are_trimmed() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let url_with_slashes = format!("{}///", server.uri());
        let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
            .base_url(url_with_slashes)
            .build("tok");

        assert_eq!(client.base_url, server.uri());
        client.suggest(&SuggestParams::new("test")).await.unwrap();
    }

    /// Non-2xx responses with non-JSON bodies surface as `Error::HttpStatus`.
    #[tokio::test]
    async fn non_json_http_error_returns_http_status() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(
                ResponseTemplate::new(502).set_body_string("<html>502 Bad Gateway</html>"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
            .base_url(server.uri())
            .build("tok");

        let err = client
            .suggest(&SuggestParams::new("test"))
            .await
            .unwrap_err();
        match err {
            Error::HttpStatus { status, body } => {
                assert_eq!(status, http::StatusCode::BAD_GATEWAY);
                assert!(body.contains("502 Bad Gateway"));
            }
            other => panic!("expected Error::HttpStatus, got {other:?}"),
        }
    }

    #[test]
    fn success_shaped_http_error_returns_http_status() {
        let body = br#"{"suggestions":[]}"#;
        let status = http::StatusCode::SERVICE_UNAVAILABLE;
        let err = check_and_deserialize::<SuggestResponse>(status, body).unwrap_err();
        assert!(matches!(err, Error::HttpStatus { status: actual, .. } if actual == status));
    }

    #[tokio::test]
    async fn oauth_http_error_returns_http_status() {
        for body in [
            "Service Unavailable",
            r#"{"access_token":"unused","expires_in":120}"#,
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/sharing/rest/oauth2/token"))
                .respond_with(ResponseTemplate::new(503).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;

            let creds = OAuthCredentials::new("cid", "csec")
                .with_token_url(format!("{}/sharing/rest/oauth2/token", server.uri()));
            let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
                .base_url(server.uri())
                .build_oauth(creds);

            let err = client.access_token().await.unwrap_err();
            match err {
                Error::HttpStatus { status, body } => {
                    assert_eq!(status, http::StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(body, "[redacted]");
                }
                other => panic!("expected Error::HttpStatus, got {other:?}"),
            }
        }
    }

    /// Generic `GeocoderClient<H>` is `Send + Sync` when `H` is `HttpClient`.
    #[test]
    fn generic_client_and_error_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GeocoderClient<CustomHyperWrapper>>();
        assert_send_sync::<GeocoderClient<Arc<CustomHyperWrapper>>>();
        assert_send_sync::<Error>();
    }

    /// `Debug` redacts static tokens and OAuth credentials regardless of
    /// HTTP transport.
    #[test]
    fn debug_redacts_secrets_with_custom_client() {
        let client =
            GeocoderClient::with_http_client(CustomHyperWrapper::new()).build("supersecret-token");
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("supersecret-token"),
            "static token leaked via Debug: {debug}"
        );

        let creds = OAuthCredentials::new("my-client-id", "my-client-secret");
        let creds_debug = format!("{creds:?}");
        assert!(!creds_debug.contains("my-client-id"));
        assert!(!creds_debug.contains("my-client-secret"));
    }

    /// `AddressRecord::with_attribute` round-trips through the JSON serializer
    /// for both string and numeric values.
    #[test]
    fn address_record_with_attribute_round_trips() {
        let rec = AddressRecord::new(7)
            .with_attribute("Address", &"1 Main St")
            .with_attribute("Postal", &90210u32);
        let bytes = json::to_vec(&rec).unwrap();
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.contains("\"OBJECTID\""));
        assert!(s.contains("\"Address\""));
        assert!(s.contains("\"1 Main St\""));
        assert!(s.contains("\"Postal\""));
        assert!(s.contains("90210"));
    }

    /// `AddressRecord::try_with_attribute` returns `Err(Error::Json)` instead
    /// of panicking when serialization fails.
    #[test]
    fn address_record_try_with_attribute_surfaces_json_error() {
        struct AlwaysFail;
        impl serde::Serialize for AlwaysFail {
            fn serialize<S: serde::Serializer>(
                &self,
                _serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("cannot serialize"))
            }
        }

        let err = AddressRecord::new(1)
            .try_with_attribute("Bad", &AlwaysFail)
            .unwrap_err();
        assert!(matches!(err, Error::Json(_)));
    }

    /// An ArcGIS error envelope with `"details": null` still surfaces as
    /// `Error::Api` with an empty `details` vec.
    #[tokio::test]
    async fn error_envelope_with_null_details_surfaces_as_api_error() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "error": {
                    "code": 400,
                    "message": "Bad request.",
                    "details": null
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
            .base_url(server.uri())
            .build("tok");

        let err = client
            .suggest(&SuggestParams::new("test"))
            .await
            .unwrap_err();
        match err {
            Error::Api {
                code,
                message,
                details,
            } => {
                assert_eq!(code, 400);
                assert_eq!(message, "Bad request.");
                assert_eq!(details.len(), 0);
            }
            other => panic!("expected Error::Api, got {other:?}"),
        }
    }

    /// Short-lived OAuth tokens (`expires_in <= 60`) are still cached instead
    /// of being treated as immediately expired by the 60s refresh skew.
    #[tokio::test]
    async fn short_lived_oauth_token_is_cached() {
        let server = MockServer::start().await;
        let token_calls = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&token_calls);
        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(move |_: &wiremock::Request| {
                counter.fetch_add(1, Ordering::SeqCst);
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "short-lived-token",
                    "expires_in": 30
                }))
            })
            .mount(&server)
            .await;

        let creds = OAuthCredentials::new("cid", "csec")
            .with_token_url(format!("{}/sharing/rest/oauth2/token", server.uri()));
        let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
            .base_url(server.uri())
            .build_oauth(creds);

        assert_eq!(&*client.access_token().await.unwrap(), "short-lived-token");
        assert_eq!(&*client.access_token().await.unwrap(), "short-lived-token");
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
    }

    /// Concurrent requests that both fail with `498` on the same stale token
    /// only trigger a single token refresh (not one per failing task).
    #[tokio::test]
    async fn concurrent_oauth_498_retries_refresh_token_once() {
        let server = MockServer::start().await;
        let token_calls = Arc::new(AtomicUsize::new(0));

        let counter = Arc::clone(&token_calls);
        Mock::given(method("POST"))
            .and(path("/sharing/rest/oauth2/token"))
            .respond_with(move |_: &wiremock::Request| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let access = if n == 0 { "stale-tok" } else { "fresh-tok" };
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": access,
                    "expires_in": 3600
                }))
            })
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(header("authorization", "Bearer stale-tok"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(20))
                    .set_body_json(serde_json::json!({
                        "error": { "code": 498, "message": "Invalid token.", "details": [] }
                    })),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .and(header("authorization", "Bearer fresh-tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "suggestions": [{ "text": "OK", "magicKey": "mk", "isCollection": false }]
            })))
            .mount(&server)
            .await;

        let creds = OAuthCredentials::new("cid", "csec")
            .with_token_url(format!("{}/sharing/rest/oauth2/token", server.uri()));
        let client = GeocoderClient::with_http_client(CustomHyperWrapper::new())
            .base_url(server.uri())
            .build_oauth(creds);

        // Prime the cache with `stale-tok` so both concurrent tasks observe it.
        assert_eq!(&*client.access_token().await.unwrap(), "stale-tok");

        let params = SuggestParams::new("a");
        let (r1, r2) = tokio::join!(client.suggest(&params), client.suggest(&params));
        assert_eq!(r1.unwrap().suggestions[0].magic_key, "mk");
        assert_eq!(r2.unwrap().suggestions[0].magic_key, "mk");
        // 1 initial token fetch + 1 shared refresh = 2 total token calls.
        assert_eq!(token_calls.load(Ordering::SeqCst), 2);
    }

    /// `ClientBuilder::timeout` configures the built-in `reqwest` client timeout.
    #[cfg(feature = "reqwest")]
    #[tokio::test]
    async fn reqwest_builder_timeout_is_applied() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/suggest"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(200))
                    .set_body_json(serde_json::json!({ "suggestions": [] })),
            )
            .mount(&server)
            .await;

        let client = GeocoderClient::builder()
            .base_url(server.uri())
            .timeout(Duration::from_millis(50))
            .connect_timeout(Duration::from_secs(5))
            .build("tok")
            .unwrap();

        let err = client
            .suggest(&SuggestParams::new("slow"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Http(_)));
    }
}

// -- Fixture-based wire-format tests ------------------------------------------

#[cfg(test)]
mod fixtures {
    use super::*;

    const FIND_ADDRESS_CANDIDATES: &str =
        include_str!("../tests/fixtures/find_address_candidates.json");
    const REVERSE_GEOCODE: &str = include_str!("../tests/fixtures/reverse_geocode.json");
    const SUGGEST: &str = include_str!("../tests/fixtures/suggest.json");
    const GEOCODE_ADDRESSES: &str = include_str!("../tests/fixtures/geocode_addresses.json");
    const SEARCH_WITHIN: &str = include_str!("../tests/fixtures/search_within.json");
    const SEARCH_WITHIN_END: &str = include_str!("../tests/fixtures/search_within_end.json");

    fn assert_wire_round_trip<T: serde::de::DeserializeOwned + serde::Serialize>(
        fixture: &str,
    ) -> T {
        let response = json::from_slice::<T>(fixture.as_bytes()).expect("fixture must deserialize");
        let encoded = json::to_vec(&response).expect("response must serialize");
        let actual: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        let expected: serde_json::Value = serde_json::from_str(fixture).unwrap();
        assert_eq!(actual, expected);
        response
    }

    #[test]
    fn search_within_pages_round_trip() {
        let first: FindAddressCandidatesResponse = assert_wire_round_trip(SEARCH_WITHIN);
        assert_eq!(first.next_start, Some(3));
        assert_eq!(first.num, Some(2));

        let last: FindAddressCandidatesResponse = assert_wire_round_trip(SEARCH_WITHIN_END);
        assert_eq!(last.next_start, Some(-1));
        assert_eq!(last.num, Some(0));
        assert_eq!(last.total, first.total);
    }

    #[test]
    fn deserialize_find_address_candidates() {
        let resp: FindAddressCandidatesResponse = assert_wire_round_trip(FIND_ADDRESS_CANDIDATES);

        assert_eq!(resp.candidates.len(), 2);

        let first = &resp.candidates[0];
        assert_eq!(
            first.address,
            "1600 Pennsylvania Ave NW, Washington, DC 20500"
        );
        assert!((first.location.x - (-77.03655)).abs() < 1e-5);
        assert!((first.location.y - 38.89767).abs() < 1e-5);
        assert!((first.score - 100.0).abs() < 1e-6);
        assert!(first.attributes.contains_key("LongLabel"));
        assert!(first.attributes.contains_key("Addr_type"));
        let extent = first.extent.expect("candidate bounds must be present");
        assert!(extent.xmin < first.location.x && first.location.x < extent.xmax);
        assert!(extent.ymin < first.location.y && first.location.y < extent.ymax);

        #[cfg(feature = "geo-types")]
        {
            let point = first.location.to_point();
            assert_eq!((point.x(), point.y()), (first.location.x, first.location.y));
            let rect = extent.to_rect();
            assert_eq!((rect.min().x, rect.min().y), (extent.xmin, extent.ymin));
            assert_eq!((rect.max().x, rect.max().y), (extent.xmax, extent.ymax));
        }

        let second = &resp.candidates[1];
        assert!(second.score < first.score);
        assert!(second.extent.is_none());

        let sr = resp
            .spatial_reference
            .expect("spatialReference must be present");
        assert_eq!(sr.wkid, 4326);
        assert_eq!(sr.latest_wkid, Some(4326));
    }

    #[test]
    fn reverse_geocode_typed_coordinates() {
        let params =
            ReverseGeocodeParams::from_coordinates(-8_574_000.0, 4_706_000.0, 3857).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&params.location).unwrap(),
            serde_json::json!({"x": -8_574_000.0, "y": 4_706_000.0, "spatialReference": {"wkid": 3857}}),
        );

        #[cfg(feature = "geo-types")]
        assert_eq!(
            ReverseGeocodeParams::from_point(
                geo_types::Point::new(-8_574_000.0, 4_706_000.0),
                3857
            )
            .unwrap(),
            params,
        );

        assert!(matches!(
            ReverseGeocodeParams::from_lon_lat(f64::NAN, 0.0),
            Err(Error::InvalidCoordinates),
        ));
    }

    #[test]
    fn deserialize_reverse_geocode() {
        let resp: ReverseGeocodeResponse = assert_wire_round_trip(REVERSE_GEOCODE);

        assert!(resp.address.contains_key("LongLabel"));
        assert!(resp.address.contains_key("City"));
        assert!(resp.address.contains_key("Addr_type"));

        assert!((resp.location.x - (-117.125)).abs() < f64::EPSILON);
        assert!((resp.location.y - 34.0625).abs() < f64::EPSILON);

        let sr = resp
            .location
            .spatial_reference
            .expect("spatialReference must be present on location");
        assert_eq!(sr.wkid, 4326);
    }

    #[test]
    fn deserialize_suggest() {
        let resp: SuggestResponse = assert_wire_round_trip(SUGGEST);

        assert_eq!(resp.suggestions.len(), 2);
        let first = &resp.suggestions[0];
        assert_eq!(first.text, "Coffee Shop");
        assert_eq!(first.magic_key, "collection-fixture-key");
        assert!(first.is_collection);

        let second = &resp.suggestions[1];
        assert_eq!(second.magic_key, "point-fixture-key");
        assert!(!second.is_collection);
    }

    #[test]
    fn deserialize_geocode_addresses() {
        let resp: GeocodeAddressesResponse = assert_wire_round_trip(GEOCODE_ADDRESSES);

        assert_eq!(resp.locations.len(), 3);

        let first = &resp.locations[0];
        assert_eq!(first.result_id, 1);
        assert!(first.attributes.contains_key("ResultID"));
        assert_eq!(first.address, "380 New York St, Redlands, CA 92373");
        assert!((first.score - 100.0).abs() < 1e-6);
        let loc = first.location.as_ref().expect("location must be present");
        assert!((loc.x - (-117.19555)).abs() < 1e-5);
        assert!(first.attributes.contains_key("LongLabel"));

        let second = &resp.locations[1];
        assert_eq!(second.result_id, 2);
        assert!(second.score < first.score);

        // third record is an unmatched result - location is null
        let unmatched = &resp.locations[2];
        assert_eq!(unmatched.result_id, 3);
        assert!(unmatched.location.is_none());
        assert!((unmatched.score - 0.0).abs() < f64::EPSILON);

        let sr = resp
            .spatial_reference
            .expect("spatialReference must be present");
        assert_eq!(sr.wkid, 4326);
    }
}
