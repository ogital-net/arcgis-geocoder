//! Integration tests for the OAuth 2.0 client-credentials flow.
//!
//! These tests make real HTTP requests to ArcGIS Online and are ignored by
//! default. When run explicitly, they require non-empty credentials.
//!
//! ## Setup
//!
//! Create a `.env` file at the workspace root (or export the variables):
//!
//! ```text
//! ARCGIS_CLIENT_ID=<your client id>
//! ARCGIS_CLIENT_SECRET=<your client secret>
//! ```
//!
//! Then run with:
//!
//! ```sh
//! cargo test --test oauth_integration -- --ignored
//! ```

use arcgis_geocoder::{
    FindAddressCandidatesParams, GeocoderClient, OAuthCredentials, SuggestParams,
};

fn required_env(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| panic!("set {name} in the environment or .env to run live OAuth tests"))
}

fn credentials_from_env() -> OAuthCredentials {
    dotenvy::dotenv().ok();
    OAuthCredentials::new(
        required_env("ARCGIS_CLIENT_ID"),
        required_env("ARCGIS_CLIENT_SECRET"),
    )
}

/// Acquires an access token directly and verifies it is non-empty.
#[tokio::test]
#[ignore = "requires ARCGIS_CLIENT_ID and ARCGIS_CLIENT_SECRET env vars"]
async fn access_token_is_non_empty() {
    let client = GeocoderClient::with_oauth_credentials(credentials_from_env()).unwrap();
    let token = client
        .access_token()
        .await
        .expect("failed to acquire access token");
    assert!(!token.is_empty(), "access_token must not be empty");
}

/// Calling `access_token()` twice returns the same token. The second call hits
/// the cache and does not make another round-trip to the token endpoint.
#[tokio::test]
#[ignore = "requires ARCGIS_CLIENT_ID and ARCGIS_CLIENT_SECRET env vars"]
async fn access_token_is_cached() {
    let client = GeocoderClient::with_oauth_credentials(credentials_from_env()).unwrap();
    let first = client.access_token().await.expect("first token fetch");
    let second = client.access_token().await.expect("second token fetch");
    assert_eq!(first, second, "cached token should match");
}

/// End-to-end geocode: resolves a well-known address and checks the top
/// candidate has a non-empty address string and a score near 100.
#[tokio::test]
#[ignore = "requires ARCGIS_CLIENT_ID and ARCGIS_CLIENT_SECRET env vars"]
async fn find_address_candidates_end_to_end() {
    let client = GeocoderClient::with_oauth_credentials(credentials_from_env()).unwrap();
    let params = FindAddressCandidatesParams {
        single_line: Some("1600 Pennsylvania Ave NW, Washington, DC".to_owned()),
        out_fields: Some("*".to_owned()),
        max_locations: Some(1),
        ..Default::default()
    };
    let resp = client
        .find_address_candidates(&params)
        .await
        .expect("find_address_candidates failed");
    assert!(
        !resp.candidates.is_empty(),
        "expected at least one candidate"
    );
    let top = &resp.candidates[0];
    assert!(
        !top.address.is_empty(),
        "top candidate address must not be empty"
    );
    assert!(
        top.score >= 90.0,
        "expected high match score, got {}",
        top.score
    );
}

/// End-to-end suggest: returns suggestions for a partial query.
#[tokio::test]
#[ignore = "requires ARCGIS_CLIENT_ID and ARCGIS_CLIENT_SECRET env vars"]
async fn suggest_end_to_end() {
    let client = GeocoderClient::with_oauth_credentials(credentials_from_env()).unwrap();
    let params = SuggestParams::new("1600 Penn");
    let resp = client.suggest(&params).await.expect("suggest failed");
    assert!(
        !resp.suggestions.is_empty(),
        "expected at least one suggestion"
    );
    let first = &resp.suggestions[0];
    assert_ne!(first.text, "");
    assert_ne!(first.magic_key, "");
}
