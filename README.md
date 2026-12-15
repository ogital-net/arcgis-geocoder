# arcgis-geocoder

An async Rust client for the [ArcGIS World Geocoding Service](https://developers.arcgis.com/documentation/mapping-and-location-services/geocoding/).
It wraps the public REST endpoints with typed request and response models. It uses
[`reqwest`](https://docs.rs/reqwest) (with rustls) by default, or any custom
HTTP transport implementing [`HttpClient`] (including
[`hyper-util`](https://docs.rs/hyper-util)).

## Endpoints

| Method                                    | ArcGIS operation        |
| ----------------------------------------- | ------------------------- |
| `GeocoderClient::find_address_candidates` | `findAddressCandidates`   |
| `GeocoderClient::reverse_geocode`         | `reverseGeocode`          |
| `GeocoderClient::suggest`                 | `suggest`                 |
| `GeocoderClient::geocode_addresses`       | `geocodeAddresses` (POST) |

## Installation

```toml
[dependencies]
arcgis-geocoder = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

By default, the `serde_json` and `reqwest` features are enabled. To swap JSON
backends, see [JSON backend](#json-backend) below.

To omit `reqwest` and bring your own HTTP client (such as a custom `hyper` /
`hyper-util` wrapper or middleware stack) via [`HttpClient`]:

```toml
arcgis-geocoder = { version = "0.1", default-features = false, features = ["serde_json"] }
```

Or enable the optional `hyper-util` feature for a built-in [`HttpClient`]
implementation on `hyper_util::client::legacy::Client`:

```toml
arcgis-geocoder = { version = "0.1", default-features = false, features = ["serde_json", "hyper-util"] }
```

## Authentication

The client supports two authentication modes.

### Static API key or token

```rust,no_run
# async fn run() -> arcgis_geocoder::Result<()> {
let client = arcgis_geocoder::GeocoderClient::with_token(
    std::env::var("ARCGIS_TOKEN").expect("ARCGIS_TOKEN not set"),
)?;
# Ok(()) }
```

### OAuth 2.0 client credentials

For app authentication, use the
[client-credentials flow](https://developers.arcgis.com/documentation/security-and-authentication/app-authentication/client-credentials-flow/).
The client requests an access token on first use and refreshes it before expiry.

```rust,no_run
use arcgis_geocoder::{GeocoderClient, OAuthCredentials};

# async fn run() -> arcgis_geocoder::Result<()> {
let creds = OAuthCredentials::new(
    std::env::var("ARCGIS_CLIENT_ID").unwrap(),
    std::env::var("ARCGIS_CLIENT_SECRET").unwrap(),
);
let client = GeocoderClient::with_oauth_credentials(creds)?;
# Ok(()) }
```

Live OAuth smoke tests are ignored by default. To run them against ArcGIS Online,
set `ARCGIS_CLIENT_ID` and `ARCGIS_CLIENT_SECRET` in the environment or a local
`.env` file, then run `cargo test --test oauth_integration -- --ignored`.

Run `cargo test --lib fixtures::` to check response JSON round-trips offline.
The forward, reverse, suggest, and pagination fixtures use captured response
shapes with synthetic data. The batch fixture is synthetic and covers both
matched and unmatched records.

## Example

```rust,no_run
use arcgis_geocoder::{FindAddressCandidatesParams, GeocoderClient};

#[tokio::main]
async fn main() -> arcgis_geocoder::Result<()> {
    let client = GeocoderClient::with_token(
        std::env::var("ARCGIS_TOKEN").expect("ARCGIS_TOKEN not set"),
    )?;

    let params = FindAddressCandidatesParams {
        single_line: Some("1600 Pennsylvania Ave NW, DC".to_owned()),
        out_fields: Some("*".to_owned()),
        ..Default::default()
    };

    let response = client.find_address_candidates(&params).await?;
    for candidate in &response.candidates {
        println!("{} (score: {})", candidate.address, candidate.score);
    }

    Ok(())
}
```

For batch geocoding, build an `AddressRecordSet` of `AddressRecord` values and
call `geocode_addresses`. `geocodeAddresses` is always billed as a stored
geocode and requires a token with the `premium:user:geocode:stored` privilege.

## Storing results

ArcGIS terms require setting `for_storage = true` on requests whose results
will be persisted. This applies to `find_address_candidates` and
`reverse_geocode`. `geocode_addresses` is always treated as stored.

## Configuration

Use `GeocoderClient::builder()` to override the base URL (for testing against
a mock server or pointing at an on-premise locator) or to adjust TLS settings
in development.

```rust,no_run
# fn run() -> arcgis_geocoder::Result<()> {
let client = arcgis_geocoder::GeocoderClient::builder()
    .base_url("https://geocode-api.arcgis.com/arcgis/rest/services/World/GeocodeServer")
    .build("my-token")?;
# Ok(()) }
```

To supply your own [`HttpClient`] implementation (such as a shared
`reqwest::Client`, a `hyper-util` client, or a custom middleware wrapper), use
`GeocoderClient::with_http_client`:

```rust,ignore
use arcgis_geocoder::GeocoderClient;

let client = GeocoderClient::with_http_client(my_http_client)
    .build("my-token");
```

## JSON backend

A JSON backend is selected at compile time. Exactly one of the following
features must be enabled:

| Feature      | Backend                                              |
| ------------ | ---------------------------------------------------- |
| `serde_json` | [`serde_json`](https://docs.rs/serde_json) (default) |
| `sonic-rs`   | [`sonic-rs`](https://docs.rs/sonic-rs)               |
| `simd-json`  | [`simd-json`](https://docs.rs/simd-json)             |

To switch backends, disable default features and re-enable your chosen HTTP
backend:

```toml
arcgis-geocoder = { version = "0.1", default-features = false, features = ["sonic-rs", "reqwest"] }
```

The active backend's value type is re-exported as `arcgis_geocoder::JsonValue`,
which is the type used for free-form `attributes` maps in response models.

## GeoRust interoperability

Enable the optional `geo-types` feature to use geocoding results with
[`geo`](https://docs.rs/geo) and other GeoRust crates:

```toml
arcgis-geocoder = { version = "0.1", features = ["geo-types"] }
```

`Location::to_point()` returns a `Point<f64>` and `Extent::to_rect()` returns
a `Rect<f64>`. Neither conversion reprojects coordinates or carries over the
spatial reference. Check the point or response's spatial reference before using
algorithms that expect longitude and latitude, especially when setting `out_sr`.

For reverse geocoding a GeoRust point, use `ReverseGeocodeParams::from_point(point, wkid)`
and supply the point's input WKID (`4326` for WGS 84 longitude/latitude).
Without the feature, use `ReverseGeocodeParams::from_lon_lat(longitude, latitude)`
for WGS 84 or `ReverseGeocodeParams::from_coordinates(x, y, wkid)` for another CRS.

## Logging

Request and response details (URL, headers with credentials redacted, and body)
are logged at the `TRACE` level via the [`log`](https://docs.rs/log) crate.

```sh
RUST_LOG=arcgis_geocoder=trace cargo run
```

## License

Licensed under the BSD 2-Clause License
