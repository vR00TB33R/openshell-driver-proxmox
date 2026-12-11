//! Read-only client for the node-local Proxmox HTTP API.
//!
//! The API serves everything the driver polls, because each `pvesh`
//! invocation costs about a second of CPU. The token has only the
//! `PVEAuditor` role on the driver's pool, so guests outside the pool are
//! invisible to it by construction.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{ClusterResource, GuestConfig, GuestSummary, PveError};
use crate::config::{ApiConfig, GuestKind};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// `user@realm!tokenid=secret`, kept out of `Debug` output.
#[derive(Clone)]
struct ApiToken(String);

impl fmt::Debug for ApiToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiToken(<redacted>)")
    }
}

impl ApiToken {
    fn parse(text: &str) -> Result<Self, PveError> {
        let token = text.trim();
        let (user, secret) = token.split_once('=').ok_or_else(|| {
            PveError::Api("token must look like user@realm!tokenid=secret".into())
        })?;
        let well_formed = user.contains('@')
            && user.contains('!')
            && !secret.is_empty()
            && !token.chars().any(char::is_whitespace);
        if well_formed {
            Ok(Self(token.to_string()))
        } else {
            Err(PveError::Api(
                "token must look like user@realm!tokenid=secret".into(),
            ))
        }
    }

    fn header(&self) -> String {
        format!("PVEAPIToken={}", self.0)
    }
}

/// Proxmox wraps every response body in `{"data": ...}`.
#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Debug, Clone)]
pub struct ApiClient {
    client: reqwest::Client,
    base_url: String,
    token: ApiToken,
}

impl ApiClient {
    /// Build a client that trusts only the Proxmox cluster CA.
    pub fn new(config: &ApiConfig) -> Result<Self, PveError> {
        let token = ApiToken::parse(&read_file(&config.token_file)?)?;
        let ca = reqwest::Certificate::from_pem(read_file(&config.ca_file)?.as_bytes()).map_err(
            |error| {
                PveError::Api(format!(
                    "invalid CA in {}: {error}",
                    config.ca_file.display()
                ))
            },
        )?;

        openshell_crypto::tls::ensure_default_provider();
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .tls_built_in_root_certs(false)
            .add_root_certificate(ca)
            // The token must only ever go to the configured endpoint.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| PveError::Api(format!("cannot build HTTP client: {error}")))?;

        Ok(Self {
            client,
            base_url: format!("{}/api2/json", config.url.trim_end_matches('/')),
            token,
        })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, PveError> {
        let response = self
            .client
            .get(format!("{}{path}", self.base_url))
            .header(reqwest::header::AUTHORIZATION, self.token.header())
            .send()
            .await
            .map_err(|error| PveError::Api(format!("GET {path}: {error}")))?;

        let status = response.status();
        if !status.is_success() {
            return Err(PveError::Status {
                path: path.to_string(),
                status: status.as_u16(),
            });
        }
        let envelope: Envelope<T> = response
            .json()
            .await
            .map_err(|error| PveError::Api(format!("GET {path}: bad response: {error}")))?;
        Ok(envelope.data)
    }
}

impl ApiClient {
    /// Guests in the driver's pool (the only ones the token can see).
    pub async fn list_guests(&self) -> Result<Vec<GuestSummary>, PveError> {
        let rows: Vec<ClusterResource> = self.get("/cluster/resources?type=vm").await?;
        Ok(rows
            .into_iter()
            .filter_map(ClusterResource::into_summary)
            .collect())
    }

    /// The guest's configuration. A guest the token cannot see (outside the
    /// pool, or deleted since the listing) is reported as not found.
    pub async fn guest_config(
        &self,
        node: &str,
        kind: GuestKind,
        vmid: u32,
    ) -> Result<GuestConfig, PveError> {
        let path = format!("/nodes/{node}/{}/{vmid}/config", kind.pve_type());
        match self
            .get::<serde_json::Map<String, serde_json::Value>>(&path)
            .await
        {
            Ok(object) => Ok(GuestConfig::from_api(&object)),
            Err(PveError::Status {
                status: 403 | 404, ..
            }) => Err(PveError::NotFound(vmid)),
            Err(error) => Err(error),
        }
    }
}

fn read_file(path: &Path) -> Result<String, PveError> {
    std::fs::read_to_string(path)
        .map_err(|error| PveError::Api(format!("cannot read {}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_parsing() {
        let token = ApiToken::parse("openshell-driver@pve!driver=1234-abcd\n").unwrap();
        assert_eq!(
            token.header(),
            "PVEAPIToken=openshell-driver@pve!driver=1234-abcd"
        );
        assert_eq!(format!("{token:?}"), "ApiToken(<redacted>)");

        for bad in [
            "",
            "secret",
            "user@pve=x",
            "user!t=x",
            "u@pve!t=",
            "u@pve!t=a b",
        ] {
            assert!(ApiToken::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn missing_token_file_is_reported() {
        let config = ApiConfig {
            token_file: "/nonexistent/token".into(),
            ..ApiConfig::default()
        };
        let error = ApiClient::new(&config).unwrap_err().to_string();
        assert!(error.contains("/nonexistent/token"), "{error}");
    }
}
