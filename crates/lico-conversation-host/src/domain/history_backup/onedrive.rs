//! OneDrive adapter for the trusted-history store port.
//!
//! The caller authorizes against OneDrive first and hands this adapter an
//! already-authorized bearer token. The adapter never logs, persists, refreshes
//! or otherwise owns that token: it borrows the credential for each request and
//! redacts it from its `Debug` output. The caller owns login and token refresh.
//!
//! Traffic crosses a narrow [`OneDriveTransport`] port so the adapter can be
//! exercised without a network. [`UreqOneDriveTransport`] is the production
//! implementation; the module's tests use a synthetic server that speaks the
//! same port with HTTP-like statuses (404/410 for missing objects, 412 for
//! immutable conflicts, and paged listings).

use std::{collections::BTreeMap, fmt, io::Read, sync::Arc, time::Duration};

use serde::Deserialize;
use thiserror::Error;
use zeroize::Zeroizing;

use super::{
    policy::StoredHistoryObject,
    store::{
        AuthorizedHistoryStore, DeviceId, HistoryStoreError, InventoryPage, InventoryVersion,
        ManifestSegment, ObjectId, SegmentId,
    },
};

/// A validated OneDrive endpoint for retained history.
///
/// The base URL is the Microsoft Graph root (or a compatible deployment), the
/// drive identifies the OneDrive drive, and the container is the path under the
/// drive root that holds objects and manifest segments. Construct it with
/// [`OneDriveHistoryConfig::new`]; invalid endpoints are rejected before any
/// request is attempted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OneDriveHistoryConfig {
    base_url: String,
    drive_id: String,
    container: String,
}

impl OneDriveHistoryConfig {
    /// Creates an endpoint configuration.
    ///
    /// `base_url` must be an absolute HTTPS root without a trailing slash,
    /// query or fragment. `drive_id` is a single path component. `container` is
    /// a relative path whose components may not be empty, `.` or `..`.
    pub fn new(
        base_url: impl Into<String>,
        drive_id: impl Into<String>,
        container: impl Into<String>,
    ) -> Result<Self, OneDriveConfigError> {
        let base_url = base_url.into();
        let drive_id = drive_id.into();
        let container = container.into();
        if !is_valid_base_url(&base_url)
            || !is_safe_path_component(&drive_id)
            || !is_safe_container(&container)
        {
            return Err(OneDriveConfigError::InvalidEndpoint);
        }
        Ok(Self {
            base_url,
            drive_id,
            container,
        })
    }

    /// The Microsoft Graph base URL, for example `https://graph.microsoft.com/v1.0`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The drive that retains history objects and manifest segments.
    pub fn drive_id(&self) -> &str {
        &self.drive_id
    }

    /// The drive-relative container path used by this adapter.
    pub fn container(&self) -> &str {
        &self.container
    }

    fn root_url(&self) -> String {
        format!(
            "{}/drives/{}/root:/{}",
            self.base_url,
            encode_component(&self.drive_id),
            self.container
                .split('/')
                .map(encode_component)
                .collect::<Vec<_>>()
                .join("/"),
        )
    }
}

/// Why a [`OneDriveHistoryConfig`] or adapter was rejected before use.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum OneDriveConfigError {
    #[error("the OneDrive endpoint configuration is invalid")]
    InvalidEndpoint,
    #[error("an authorized bearer token is required")]
    MissingAccessToken,
}

/// The HTTP method of a [`OneDriveRequest`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OneDriveMethod {
    Get,
    Put,
}

impl OneDriveMethod {
    /// The wire spelling of this method.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Put => "PUT",
        }
    }
}

/// One request handed to a [`OneDriveTransport`].
///
/// The bearer token is deliberately not a field: it is passed separately to the
/// transport, so request values can be recorded or formatted without exposing
/// credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OneDriveRequest {
    pub method: OneDriveMethod,
    pub url: String,
    /// `If-None-Match`, used to make a write conditional and immutable.
    pub if_none_match: Option<String>,
    pub body: Option<Vec<u8>>,
}

/// One HTTP-like response from a [`OneDriveTransport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OneDriveResponse {
    pub status: u16,
    /// Response headers with lowercase names, for transport implementations
    /// whose callers need to inspect them.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl OneDriveResponse {
    /// Returns a response header by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// The transport failed before an HTTP response was available.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OneDriveTransportError;

/// The narrow network seam used by [`OneDriveHistoryStore`].
///
/// Implementations exchange one request and borrow the bearer token for that
/// exchange only. They must not retain, log or persist the token. This port
/// exists so a synthetic server can drive the adapter in tests without
/// pretending that a vendor SDK is the contract.
pub trait OneDriveTransport: Sync {
    fn exchange(
        &self,
        request: OneDriveRequest,
        bearer_token: &str,
    ) -> Result<OneDriveResponse, OneDriveTransportError>;
}

impl<T: OneDriveTransport + Send + Sync + ?Sized> OneDriveTransport for Arc<T> {
    fn exchange(
        &self,
        request: OneDriveRequest,
        bearer_token: &str,
    ) -> Result<OneDriveResponse, OneDriveTransportError> {
        (**self).exchange(request, bearer_token)
    }
}

/// Production [`OneDriveTransport`] backed by `ureq`.
#[derive(Clone)]
pub struct UreqOneDriveTransport {
    agent: ureq::Agent,
}

impl UreqOneDriveTransport {
    /// Builds a transport with bounded connect and overall timeouts.
    pub fn new() -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                .build(),
        }
    }
}

impl Default for UreqOneDriveTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for UreqOneDriveTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UreqOneDriveTransport")
            .finish_non_exhaustive()
    }
}

impl OneDriveTransport for UreqOneDriveTransport {
    fn exchange(
        &self,
        request: OneDriveRequest,
        bearer_token: &str,
    ) -> Result<OneDriveResponse, OneDriveTransportError> {
        let mut pending = self
            .agent
            .request(request.method.as_str(), &request.url)
            .set("Authorization", &format!("Bearer {bearer_token}"))
            .set("Accept", "application/json");
        if let Some(condition) = &request.if_none_match {
            pending = pending.set("If-None-Match", condition);
        }
        let outcome = match request.body {
            Some(body) => pending
                .set("Content-Type", "application/json")
                .send_bytes(&body),
            None => pending.call(),
        };
        let response = match outcome {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(_)) => return Err(OneDriveTransportError),
        };
        let status = response.status();
        let headers = response
            .headers_names()
            .into_iter()
            .filter_map(|name| {
                response
                    .header(&name)
                    .map(|value| (name.to_ascii_lowercase(), value.to_owned()))
            })
            .collect();
        let mut body = Vec::new();
        response
            .into_reader()
            .read_to_end(&mut body)
            .map_err(|_| OneDriveTransportError)?;
        Ok(OneDriveResponse {
            status,
            headers,
            body,
        })
    }
}

/// A history store backed by OneDrive and an already-authorized bearer token.
///
/// Writes are conditional (`If-None-Match: *`). A rejected immutable write is
/// resolved by reading the existing value: identical content is accepted and
/// different content is [`HistoryStoreError::ImmutableConflict`]. A read of a
/// missing object returns [`HistoryStoreError::ObjectMissing`] and never a
/// synthetic or default body.
pub struct OneDriveHistoryStore<T: OneDriveTransport> {
    config: OneDriveHistoryConfig,
    access_token: Zeroizing<String>,
    transport: T,
}

impl<T: OneDriveTransport> OneDriveHistoryStore<T> {
    /// Builds an adapter around an authorized token and a transport.
    ///
    /// The token is validated for presence and header safety, then held only in
    /// memory for the lifetime of the adapter. It is never written anywhere.
    pub fn new(
        config: OneDriveHistoryConfig,
        access_token: impl Into<String>,
        transport: T,
    ) -> Result<Self, OneDriveConfigError> {
        let access_token = access_token.into();
        if access_token.is_empty() || access_token.chars().any(char::is_whitespace) {
            return Err(OneDriveConfigError::MissingAccessToken);
        }
        Ok(Self {
            config,
            access_token: Zeroizing::new(access_token),
            transport,
        })
    }

    fn exchange(&self, request: OneDriveRequest) -> Result<OneDriveResponse, HistoryStoreError> {
        self.transport
            .exchange(request, self.access_token.as_str())
            .map_err(|_| HistoryStoreError::ProviderFailure)
    }

    fn get_bytes(&self, url: String) -> Result<OneDriveResponse, HistoryStoreError> {
        self.exchange(OneDriveRequest {
            method: OneDriveMethod::Get,
            url,
            if_none_match: None,
            body: None,
        })
    }

    fn put_bytes(&self, url: String, body: Vec<u8>) -> Result<OneDriveResponse, HistoryStoreError> {
        self.exchange(OneDriveRequest {
            method: OneDriveMethod::Put,
            url,
            if_none_match: Some("*".to_owned()),
            body: Some(body),
        })
    }

    fn object_url(&self, object_id: &ObjectId) -> String {
        format!(
            "{}/objects/{}",
            self.config.root_url(),
            encode_component(object_id.as_str())
        )
    }

    fn segment_url(&self, device_id: &DeviceId, segment_id: &SegmentId) -> String {
        format!(
            "{}/manifest/segments/{}/{}",
            self.config.root_url(),
            encode_component(device_id.as_str()),
            encode_component(segment_id.as_str())
        )
    }

    fn read_existing_object(
        &self,
        object_id: &ObjectId,
    ) -> Result<StoredHistoryObject, HistoryStoreError> {
        let response = self.get_bytes(self.object_url(object_id))?;
        match response.status {
            200 => serde_json::from_slice(&response.body)
                .map_err(|_| HistoryStoreError::ProviderFailure),
            401 | 403 => Err(HistoryStoreError::AccessRequired),
            _ => Err(HistoryStoreError::ProviderFailure),
        }
    }

    fn read_existing_segment(
        &self,
        device_id: &DeviceId,
        segment_id: &SegmentId,
    ) -> Result<ManifestSegment, HistoryStoreError> {
        let response = self.get_bytes(self.segment_url(device_id, segment_id))?;
        match response.status {
            200 => serde_json::from_slice(&response.body)
                .map_err(|_| HistoryStoreError::ProviderFailure),
            401 | 403 => Err(HistoryStoreError::AccessRequired),
            _ => Err(HistoryStoreError::ProviderFailure),
        }
    }
}

impl<T: OneDriveTransport> fmt::Debug for OneDriveHistoryStore<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OneDriveHistoryStore")
            .field("base_url", &self.config.base_url)
            .field("drive_id", &self.config.drive_id)
            .field("container", &self.config.container)
            .field("access_token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl<T: OneDriveTransport> AuthorizedHistoryStore for OneDriveHistoryStore<T> {
    fn list_manifest_page(&self, cursor: Option<&str>) -> Result<InventoryPage, HistoryStoreError> {
        let url = match cursor {
            Some(cursor) => format!(
                "{}/manifest?cursor={}",
                self.config.root_url(),
                encode_component(cursor)
            ),
            None => format!("{}/manifest", self.config.root_url()),
        };
        let response = self.get_bytes(url)?;
        if response.status != 200 {
            return Err(provider_status_error(response.status));
        }
        let page: ManifestPage = serde_json::from_slice(&response.body)
            .map_err(|_| HistoryStoreError::InvalidManifest)?;
        if page.next_cursor.as_deref() == Some("") {
            return Err(HistoryStoreError::InvalidManifest);
        }
        let version =
            InventoryVersion::new(page.version).map_err(|_| HistoryStoreError::InvalidManifest)?;
        for segment in &page.segments {
            validate_segment(segment)?;
        }
        Ok(InventoryPage {
            version,
            segments: page.segments,
            next_cursor: page.next_cursor,
        })
    }

    fn get_immutable(
        &self,
        object_id: &ObjectId,
        frozen_version: &InventoryVersion,
    ) -> Result<StoredHistoryObject, HistoryStoreError> {
        let url = format!(
            "{}?inventoryVersion={}",
            self.object_url(object_id),
            encode_component(frozen_version.as_str())
        );
        let response = self.get_bytes(url)?;
        match response.status {
            200 => {
                let object: StoredHistoryObject = serde_json::from_slice(&response.body)
                    .map_err(|_| HistoryStoreError::ProviderFailure)?;
                if &object.header.object_id != object_id {
                    return Err(HistoryStoreError::ProviderFailure);
                }
                Ok(object)
            }
            404 | 410 => Err(HistoryStoreError::ObjectMissing),
            409 => Err(HistoryStoreError::StaleInventory),
            status => Err(provider_status_error(status)),
        }
    }

    fn put_immutable(&mut self, object: StoredHistoryObject) -> Result<(), HistoryStoreError> {
        let object_id = object.header.object_id.clone();
        let body = serde_json::to_vec(&object).map_err(|_| HistoryStoreError::ProviderFailure)?;
        let response = self.put_bytes(self.object_url(&object_id), body)?;
        match response.status {
            200 | 201 | 204 => Ok(()),
            412 => {
                let existing = self.read_existing_object(&object_id)?;
                if existing == object {
                    Ok(())
                } else {
                    Err(HistoryStoreError::ImmutableConflict)
                }
            }
            status => Err(provider_status_error(status)),
        }
    }

    fn append_manifest_segment(
        &mut self,
        segment: ManifestSegment,
    ) -> Result<(), HistoryStoreError> {
        validate_segment(&segment)?;
        let device_id = segment.device_id.clone();
        let segment_id = segment.segment_id.clone();
        let body = serde_json::to_vec(&segment).map_err(|_| HistoryStoreError::ProviderFailure)?;
        let response = self.put_bytes(self.segment_url(&device_id, &segment_id), body)?;
        match response.status {
            200 | 201 | 204 => Ok(()),
            412 => {
                let existing = self.read_existing_segment(&device_id, &segment_id)?;
                if existing == segment {
                    Ok(())
                } else {
                    Err(HistoryStoreError::ImmutableConflict)
                }
            }
            status => Err(provider_status_error(status)),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestPage {
    version: String,
    #[serde(default)]
    segments: Vec<ManifestSegment>,
    #[serde(default)]
    next_cursor: Option<String>,
}

fn validate_segment(segment: &ManifestSegment) -> Result<(), HistoryStoreError> {
    if segment.format_version != 1
        || segment
            .entries
            .windows(2)
            .any(|pair| pair[0].object_id >= pair[1].object_id)
    {
        return Err(HistoryStoreError::InvalidManifest);
    }
    DeviceId::new(segment.device_id.as_str()).map_err(|_| HistoryStoreError::InvalidManifest)?;
    SegmentId::new(segment.segment_id.as_str()).map_err(|_| HistoryStoreError::InvalidManifest)?;
    for entry in &segment.entries {
        ObjectId::new(entry.object_id.as_str()).map_err(|_| HistoryStoreError::InvalidManifest)?;
    }
    Ok(())
}

fn provider_status_error(status: u16) -> HistoryStoreError {
    match status {
        401 | 403 => HistoryStoreError::AccessRequired,
        _ => HistoryStoreError::ProviderFailure,
    }
}

fn is_valid_base_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    !rest.is_empty()
        && !value.ends_with('/')
        && !value.contains('?')
        && !value.contains('#')
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

fn is_safe_path_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

fn is_safe_container(value: &str) -> bool {
    value.split('/').all(is_safe_path_component)
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set.
fn encode_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

#[cfg(test)]
#[path = "onedrive_tests.rs"]
mod tests;
