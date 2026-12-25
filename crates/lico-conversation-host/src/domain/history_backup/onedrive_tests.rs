use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{
    OneDriveConfigError, OneDriveHistoryConfig, OneDriveHistoryStore, OneDriveMethod,
    OneDriveRequest, OneDriveResponse, OneDriveTransport, OneDriveTransportError,
};
use crate::domain::history_backup::{
    AuthorizedHistoryStore, ContentKind, DeviceId, HistoryKeySource, HistoryStoreError,
    InventoryVersion, ManifestEntry, ManifestSegment, ObjectId, SegmentId, StoredHistoryObject,
    append_backup_segment, open_history_object,
    policy::{StorageMode, digest},
    seal_history_object,
};

const TOKEN: &str = "synthetic-bearer-token";

struct PanicKeys;

impl HistoryKeySource for PanicKeys {
    fn key_for_generation(&self, generation: u64) -> Option<Zeroizing<[u8; 32]>> {
        panic!("ProviderManaged objects must not consult keys (generation {generation})")
    }
}

fn fixture_entry(id: &str, value: Value) -> (ManifestEntry, Vec<u8>) {
    let bytes = serde_json::to_vec(&value).unwrap();
    let entry = ManifestEntry {
        object_id: ObjectId::new(id).unwrap(),
        content_kind: ContentKind::SemanticConversation,
        storage_mode: StorageMode::ProviderManaged,
        canonical_length: bytes.len() as u64,
        canonical_digest: digest(&bytes),
    };
    (entry, bytes)
}

fn segment(device: &str, segment: &str, entries: Vec<ManifestEntry>) -> ManifestSegment {
    ManifestSegment::new(
        DeviceId::new(device).unwrap(),
        SegmentId::new(segment).unwrap(),
        entries,
    )
    .unwrap()
}

fn entry_json(id: &str) -> Value {
    json!({
        "objectId": id,
        "contentKind": "semantic-conversation",
        "storageMode": {"kind": "provider-managed"},
        "canonicalLength": 1,
        "canonicalDigest": vec![0_u8; 32],
    })
}

fn assert_store_error<T>(result: Result<T, HistoryStoreError>, expected: HistoryStoreError) {
    match result {
        Err(error) => assert_eq!(error, expected),
        Ok(_) => panic!("expected {expected:?}, got an object"),
    }
}

fn synthetic_endpoint() -> (OneDriveHistoryConfig, Arc<SyntheticOneDriveServer>) {
    let config = OneDriveHistoryConfig::new(
        "https://synthetic.onedrive.example/v1.0",
        "drive-1",
        "licoup-history",
    )
    .unwrap();
    let server = Arc::new(SyntheticOneDriveServer::new(&config));
    (config, server)
}

#[test]
fn append_list_and_open_follow_the_trusted_history_contract() {
    let (config, server) = synthetic_endpoint();
    let mut store = OneDriveHistoryStore::new(config, TOKEN, Arc::clone(&server)).unwrap();
    let (first_entry, first_bytes) = fixture_entry(
        "conversation/c1/revision/e1",
        json!({"id":"c1","revision":"e1","parts":["hello"]}),
    );
    let (second_entry, second_bytes) = fixture_entry(
        "conversation/c1/revision/e2",
        json!({"id":"c1","revision":"e2","parts":["hello","again"]}),
    );
    let first_object = seal_history_object(&first_entry, &first_bytes, &PanicKeys).unwrap();
    let second_object = seal_history_object(&second_entry, &second_bytes, &PanicKeys).unwrap();
    let first_segment = segment("device-a", "segment-1", vec![first_entry.clone()]);
    let second_segment = segment("device-b", "segment-1", vec![second_entry.clone()]);

    append_backup_segment(
        &mut store,
        vec![first_object.clone()],
        first_segment.clone(),
    )
    .unwrap();
    append_backup_segment(
        &mut store,
        vec![second_object.clone()],
        second_segment.clone(),
    )
    .unwrap();

    let first_page = store.list_manifest_page(None).unwrap();
    assert_eq!(first_page.version.as_str(), "inventory-2");
    assert_eq!(first_page.segments, vec![first_segment]);
    let cursor = first_page
        .next_cursor
        .clone()
        .expect("the first page leaves a second page behind");
    let second_page = store.list_manifest_page(Some(&cursor)).unwrap();
    assert_eq!(second_page.version, first_page.version);
    assert_eq!(second_page.segments, vec![second_segment]);
    assert_eq!(second_page.next_cursor, None);

    let first = store
        .get_immutable(&first_entry.object_id, &second_page.version)
        .unwrap();
    assert!(first == first_object);
    assert_eq!(
        open_history_object(&first_entry, &first, &PanicKeys).unwrap(),
        first_bytes
    );
    let second = store
        .get_immutable(&second_entry.object_id, &second_page.version)
        .unwrap();
    assert!(second == second_object);
    assert_eq!(
        open_history_object(&second_entry, &second, &PanicKeys).unwrap(),
        second_bytes
    );

    assert!(
        !format!("{store:?}").contains(TOKEN),
        "the adapter never prints its bearer token"
    );
    let requests = server.requests();
    assert!(requests.iter().all(|request| request.bearer_token == TOKEN));
    assert!(
        requests
            .iter()
            .filter(|request| request.method == OneDriveMethod::Put)
            .all(|request| request.if_none_match.as_deref() == Some("*")),
        "every immutable write is conditional"
    );
}

#[test]
fn immutable_conflicts_compare_the_existing_value() {
    let (config, server) = synthetic_endpoint();
    let mut store = OneDriveHistoryStore::new(config, TOKEN, Arc::clone(&server)).unwrap();
    let (entry, bytes) = fixture_entry(
        "conversation/c1/revision/e1",
        json!({"id":"c1","revision":"e1"}),
    );
    let object = seal_history_object(&entry, &bytes, &PanicKeys).unwrap();
    let manifest = segment("device-a", "segment-1", vec![entry]);
    append_backup_segment(&mut store, vec![object.clone()], manifest.clone()).unwrap();

    // Repeating an exact immutable write is accepted even though the
    // synthetic server answers every conditional write with 412.
    store.put_immutable(object.clone()).unwrap();
    store.append_manifest_segment(manifest.clone()).unwrap();

    let mut changed_object = object;
    changed_object.body.push(b'!');
    assert_eq!(
        store.put_immutable(changed_object),
        Err(HistoryStoreError::ImmutableConflict)
    );

    let (other_entry, _) = fixture_entry(
        "conversation/c1/revision/e2",
        json!({"id":"c1","revision":"e2"}),
    );
    let changed_segment = segment("device-a", "segment-1", vec![other_entry]);
    assert_eq!(
        store.append_manifest_segment(changed_segment),
        Err(HistoryStoreError::ImmutableConflict)
    );
}

#[test]
fn missing_objects_are_explicitly_unavailable_and_never_substituted() {
    let (config, server) = synthetic_endpoint();
    let mut store = OneDriveHistoryStore::new(config, TOKEN, Arc::clone(&server)).unwrap();
    let (entry, bytes) = fixture_entry(
        "conversation/c1/revision/e1",
        json!({"id":"c1","revision":"e1"}),
    );
    let object = seal_history_object(&entry, &bytes, &PanicKeys).unwrap();
    append_backup_segment(
        &mut store,
        vec![object],
        segment("device-a", "segment-1", vec![entry.clone()]),
    )
    .unwrap();
    let version = store.list_manifest_page(None).unwrap().version;

    for status in [404_u16, 410] {
        server.expire_object(&entry.object_id, status);
        assert_store_error(
            store.get_immutable(&entry.object_id, &version),
            HistoryStoreError::ObjectMissing,
        );
    }
}

#[test]
fn malformed_manifest_pages_are_rejected_without_inventing_a_manifest() {
    let (config, server) = synthetic_endpoint();
    let store = OneDriveHistoryStore::new(config, TOKEN, Arc::clone(&server)).unwrap();
    let unsorted_page = json!({
        "version": "inventory-0",
        "segments": [{
            "formatVersion": 1,
            "deviceId": "device-a",
            "segmentId": "segment-1",
            "entries": [
                entry_json("conversation/c1/revision/e2"),
                entry_json("conversation/c1/revision/e1"),
            ],
        }],
        "nextCursor": null,
    });
    let future_format_page = json!({
        "version": "inventory-0",
        "segments": [{
            "formatVersion": 2,
            "deviceId": "device-a",
            "segmentId": "segment-1",
            "entries": [],
        }],
        "nextCursor": null,
    });
    let cases = vec![
        b"not a manifest page".to_vec(),
        serde_json::to_vec(&json!({"segments": [], "nextCursor": null})).unwrap(),
        serde_json::to_vec(&json!({"version": "", "segments": [], "nextCursor": null})).unwrap(),
        serde_json::to_vec(&json!({"version": "inventory-0", "segments": [], "nextCursor": ""}))
            .unwrap(),
        serde_json::to_vec(&unsorted_page).unwrap(),
        serde_json::to_vec(&future_format_page).unwrap(),
    ];

    for body in cases {
        server.set_raw_page(body);
        assert_eq!(
            store.list_manifest_page(None),
            Err(HistoryStoreError::InvalidManifest)
        );
    }
}

#[test]
fn a_frozen_version_that_is_no_longer_current_is_stale() {
    let (config, server) = synthetic_endpoint();
    let mut store = OneDriveHistoryStore::new(config, TOKEN, Arc::clone(&server)).unwrap();
    let (first_entry, first_bytes) = fixture_entry(
        "conversation/c1/revision/e1",
        json!({"id":"c1","revision":"e1"}),
    );
    let (second_entry, second_bytes) = fixture_entry(
        "conversation/c1/revision/e2",
        json!({"id":"c1","revision":"e2"}),
    );
    append_backup_segment(
        &mut store,
        vec![seal_history_object(&first_entry, &first_bytes, &PanicKeys).unwrap()],
        segment("device-a", "segment-1", vec![first_entry.clone()]),
    )
    .unwrap();
    let frozen = store.list_manifest_page(None).unwrap().version;

    append_backup_segment(
        &mut store,
        vec![seal_history_object(&second_entry, &second_bytes, &PanicKeys).unwrap()],
        segment("device-b", "segment-1", vec![second_entry]),
    )
    .unwrap();
    assert_store_error(
        store.get_immutable(&first_entry.object_id, &frozen),
        HistoryStoreError::StaleInventory,
    );
    let current = store.list_manifest_page(None).unwrap().version;
    assert!(
        store
            .get_immutable(&first_entry.object_id, &current)
            .is_ok()
    );
}

#[test]
fn provider_failures_map_to_one_clear_error() {
    let (config, server) = synthetic_endpoint();
    let wrong_token =
        OneDriveHistoryStore::new(config.clone(), "not-the-token", Arc::clone(&server)).unwrap();
    assert_eq!(
        wrong_token.list_manifest_page(None),
        Err(HistoryStoreError::AccessRequired)
    );

    let mut store = OneDriveHistoryStore::new(config, TOKEN, Arc::clone(&server)).unwrap();
    server.fail_transport();
    assert_eq!(
        store.list_manifest_page(None),
        Err(HistoryStoreError::ProviderFailure)
    );
    let (entry, bytes) = fixture_entry(
        "conversation/c1/revision/e1",
        json!({"id":"c1","revision":"e1"}),
    );
    let object = seal_history_object(&entry, &bytes, &PanicKeys).unwrap();
    assert_eq!(
        store.put_immutable(object),
        Err(HistoryStoreError::ProviderFailure)
    );
    assert_store_error(
        store.get_immutable(
            &entry.object_id,
            &InventoryVersion::new("inventory-0").unwrap(),
        ),
        HistoryStoreError::ProviderFailure,
    );
}

#[test]
fn endpoint_and_token_configuration_are_validated_before_use() {
    assert_eq!(
        OneDriveHistoryConfig::new("http://insecure.example", "drive-1", "history"),
        Err(OneDriveConfigError::InvalidEndpoint)
    );
    assert_eq!(
        OneDriveHistoryConfig::new(
            "https://synthetic.onedrive.example/v1.0",
            "drive/one",
            "history"
        ),
        Err(OneDriveConfigError::InvalidEndpoint)
    );
    assert_eq!(
        OneDriveHistoryConfig::new(
            "https://synthetic.onedrive.example/v1.0",
            "drive-1",
            "../history"
        ),
        Err(OneDriveConfigError::InvalidEndpoint)
    );
    let config = OneDriveHistoryConfig::new(
        "https://synthetic.onedrive.example/v1.0",
        "drive-1",
        "licoup-history",
    )
    .unwrap();
    let server = Arc::new(SyntheticOneDriveServer::new(&config));
    assert_eq!(
        OneDriveHistoryStore::new(config, "token with spaces", server).unwrap_err(),
        OneDriveConfigError::MissingAccessToken
    );
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RecordedRequest {
    method: OneDriveMethod,
    path: String,
    cursor: Option<String>,
    inventory_version: Option<String>,
    if_none_match: Option<String>,
    bearer_token: String,
}

struct SyntheticServerState {
    root_url: String,
    token: String,
    version: String,
    version_counter: u64,
    page_size: usize,
    raw_page: Option<Vec<u8>>,
    fail_transport: bool,
    segments: Vec<ManifestSegment>,
    objects: BTreeMap<ObjectId, StoredHistoryObject>,
    unavailable: BTreeMap<ObjectId, u16>,
    requests: Vec<RecordedRequest>,
}

/// A synthetic OneDrive endpoint that implements the same narrow transport
/// port as production, including HTTP status semantics and paged listings.
struct SyntheticOneDriveServer {
    state: Mutex<SyntheticServerState>,
}

impl SyntheticOneDriveServer {
    fn new(config: &OneDriveHistoryConfig) -> Self {
        Self {
            state: Mutex::new(SyntheticServerState {
                root_url: config.root_url(),
                token: TOKEN.to_owned(),
                version: "inventory-0".to_owned(),
                version_counter: 0,
                page_size: 1,
                raw_page: None,
                fail_transport: false,
                segments: Vec::new(),
                objects: BTreeMap::new(),
                unavailable: BTreeMap::new(),
                requests: Vec::new(),
            }),
        }
    }

    fn expire_object(&self, object_id: &ObjectId, status: u16) {
        self.state
            .lock()
            .unwrap()
            .unavailable
            .insert(object_id.clone(), status);
    }

    fn set_raw_page(&self, body: Vec<u8>) {
        self.state.lock().unwrap().raw_page = Some(body);
    }

    fn fail_transport(&self) {
        self.state.lock().unwrap().fail_transport = true;
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl OneDriveTransport for SyntheticOneDriveServer {
    fn exchange(
        &self,
        request: OneDriveRequest,
        bearer_token: &str,
    ) -> Result<OneDriveResponse, OneDriveTransportError> {
        let mut state = self.state.lock().unwrap();
        let (path, query) = request
            .url
            .split_once('?')
            .unwrap_or((request.url.as_str(), ""));
        let params = parse_query(query);
        state.requests.push(RecordedRequest {
            method: request.method,
            path: path.to_owned(),
            cursor: params.get("cursor").cloned(),
            inventory_version: params.get("inventoryVersion").cloned(),
            if_none_match: request.if_none_match.clone(),
            bearer_token: bearer_token.to_owned(),
        });
        if state.fail_transport {
            return Err(OneDriveTransportError);
        }
        if bearer_token != state.token {
            return Ok(json_response(401, &json!({"error": "unauthorized"})));
        }
        Ok(route(&mut state, &request, &params))
    }
}

fn route(
    state: &mut SyntheticServerState,
    request: &OneDriveRequest,
    params: &BTreeMap<String, String>,
) -> OneDriveResponse {
    let path = request
        .url
        .split_once('?')
        .map_or(request.url.as_str(), |(path, _)| path);
    let Some(relative) = path.strip_prefix(&state.root_url) else {
        return not_found(404);
    };
    match (request.method, relative) {
        (OneDriveMethod::Get, "/manifest") => {
            list_page(state, params.get("cursor").map(String::as_str))
        }
        (OneDriveMethod::Get, path) if path.starts_with("/objects/") => {
            get_object(state, path, params.get("inventoryVersion"))
        }
        (OneDriveMethod::Put, path) if path.starts_with("/objects/") => {
            put_object(state, path, request)
        }
        (OneDriveMethod::Get, path) if path.starts_with("/manifest/segments/") => {
            get_segment(state, path)
        }
        (OneDriveMethod::Put, path) if path.starts_with("/manifest/segments/") => {
            put_segment(state, path, request)
        }
        _ => not_found(404),
    }
}

fn list_page(state: &mut SyntheticServerState, cursor: Option<&str>) -> OneDriveResponse {
    if let Some(body) = &state.raw_page {
        return OneDriveResponse {
            status: 200,
            headers: json_headers(),
            body: body.clone(),
        };
    }
    let start = match cursor {
        Some(cursor) => match cursor.parse::<usize>() {
            Ok(start) if start <= state.segments.len() => start,
            _ => return empty_response(400),
        },
        None => 0,
    };
    let end = (start + state.page_size).min(state.segments.len());
    let page = json!({
        "version": state.version,
        "segments": &state.segments[start..end],
        "nextCursor": (end < state.segments.len()).then(|| end.to_string()),
    });
    json_response(200, &page)
}

fn get_object(
    state: &SyntheticServerState,
    path: &str,
    inventory_version: Option<&String>,
) -> OneDriveResponse {
    let Some(object_id) = object_id_from_path(path) else {
        return empty_response(400);
    };
    if let Some(status) = state.unavailable.get(&object_id) {
        return not_found(*status);
    }
    if let Some(version) = inventory_version
        && version.as_str() != state.version
    {
        return empty_response(409);
    }
    match state.objects.get(&object_id) {
        Some(object) => json_response(200, object),
        None => not_found(404),
    }
}

fn put_object(
    state: &mut SyntheticServerState,
    path: &str,
    request: &OneDriveRequest,
) -> OneDriveResponse {
    let Some(object_id) = object_id_from_path(path) else {
        return empty_response(400);
    };
    if request.if_none_match.as_deref() != Some("*") {
        return empty_response(400);
    }
    let Some(body) = &request.body else {
        return empty_response(400);
    };
    let Ok(object) = serde_json::from_slice::<StoredHistoryObject>(body) else {
        return empty_response(400);
    };
    if object.header.object_id != object_id {
        return empty_response(400);
    }
    if state.objects.contains_key(&object_id) {
        return empty_response(412);
    }
    state.objects.insert(object_id, object);
    empty_response(201)
}

fn get_segment(state: &SyntheticServerState, path: &str) -> OneDriveResponse {
    let Some((device_id, segment_id)) = segment_key_from_path(path) else {
        return empty_response(400);
    };
    match state
        .segments
        .iter()
        .find(|segment| segment.device_id == device_id && segment.segment_id == segment_id)
    {
        Some(segment) => json_response(200, segment),
        None => not_found(404),
    }
}

fn put_segment(
    state: &mut SyntheticServerState,
    path: &str,
    request: &OneDriveRequest,
) -> OneDriveResponse {
    let Some((device_id, segment_id)) = segment_key_from_path(path) else {
        return empty_response(400);
    };
    if request.if_none_match.as_deref() != Some("*") {
        return empty_response(400);
    }
    let Some(body) = &request.body else {
        return empty_response(400);
    };
    let Ok(segment) = serde_json::from_slice::<ManifestSegment>(body) else {
        return empty_response(400);
    };
    if segment.device_id != device_id || segment.segment_id != segment_id {
        return empty_response(400);
    }
    if state
        .segments
        .iter()
        .any(|existing| existing.device_id == device_id && existing.segment_id == segment_id)
    {
        return empty_response(412);
    }
    state.segments.push(segment);
    state.version_counter += 1;
    state.version = format!("inventory-{}", state.version_counter);
    empty_response(201)
}

fn object_id_from_path(path: &str) -> Option<ObjectId> {
    let encoded = path.strip_prefix("/objects/")?;
    if encoded.contains('/') {
        return None;
    }
    ObjectId::new(decode_component(encoded)?).ok()
}

fn segment_key_from_path(path: &str) -> Option<(DeviceId, SegmentId)> {
    let remainder = path.strip_prefix("/manifest/segments/")?;
    let (device, segment) = remainder.split_once('/')?;
    if segment.contains('/') {
        return None;
    }
    Some((
        DeviceId::new(decode_component(device)?).ok()?,
        SegmentId::new(decode_component(segment)?).ok()?,
    ))
}

fn parse_query(query: &str) -> BTreeMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((decode_component(key)?, decode_component(value)?))
        })
        .collect()
}

fn decode_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_value(*bytes.get(index + 1)?)?;
            let low = hex_value(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn json_headers() -> BTreeMap<String, String> {
    BTreeMap::from([("content-type".to_owned(), "application/json".to_owned())])
}

fn json_response(status: u16, body: &impl serde::Serialize) -> OneDriveResponse {
    OneDriveResponse {
        status,
        headers: json_headers(),
        body: serde_json::to_vec(body).expect("synthetic response serializes"),
    }
}

fn empty_response(status: u16) -> OneDriveResponse {
    OneDriveResponse {
        status,
        headers: BTreeMap::new(),
        body: Vec::new(),
    }
}

fn not_found(status: u16) -> OneDriveResponse {
    json_response(
        status,
        &json!({
            "error": {
                "code": "itemNotFound",
                "message": "The resource could not be found.",
            },
        }),
    )
}
