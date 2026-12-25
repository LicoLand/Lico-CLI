//! Pure L0 contract layer for Lico.
//!
//! This crate owns only contracts — canonical 8-domain CLI/RPC descriptors,
//! route tables, typed client errors, JSON-RPC 2.0 envelopes, and governed
//! client-state collection schemas (including `appearance-preferences` and
//! `appearance-variables`). It carries zero database, process, filesystem, or
//! network runtime logic. Changes outside this contract layer and
//! `lico-extension-contracts` are lower-risk implementation changes.

pub mod client_state;
pub mod domains;
pub mod errors;
pub mod ports_conv_host;
pub mod ports_custody_net;
pub mod ports_runtime_mcp;
pub mod routes;
pub mod rpc;

pub use client_state::{
    APPEARANCE_PREFERENCES_COLLECTION, APPEARANCE_PREFERENCES_SCHEMA,
    APPEARANCE_VARIABLES_COLLECTION, APPEARANCE_VARIABLES_SCHEMA, AppearancePreferencesDocument,
    AppearanceVariablesDocument, CLIENT_STATE_COLLECTIONS, CollectionContract,
    CollectionMutability, find_collection_contract,
};
pub use domains::{
    CommandError, CommandRequest, CommandResponse, DomainChannel, DomainDescriptor, DomainId,
    LockPolicy, RouteResolution, RouteSpec, map_legacy_by_routes, match_longest_route,
    run_with_bulkhead, strip_trailing_json, validate_domain_args,
};
pub use errors::{
    ClientError, ClientErrorCode, ClientErrorComponent, ClientErrorRecovery, ClientErrorStage,
};
pub use routes::{
    ISOLATED_NON_CONVERSATION_DOMAINS, domain_catalog, find_domain_descriptor,
    is_isolated_non_conversation_cli_args, map_legacy_command,
};
pub use rpc::{
    CliExecuteParams, CliExecuteResult, RpcErrorPayload, RpcRequest, RpcResponse,
    STDIO_RPC_MAX_REQUEST_BYTES, STDIO_RPC_MAX_RESPONSE_BYTES,
};
