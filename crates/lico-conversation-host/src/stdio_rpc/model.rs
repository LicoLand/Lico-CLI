use super::*;

pub enum StdioRpcLine {
    Eof,
    Request(Vec<u8>),
    TooLarge,
}

#[derive(Debug)]
pub enum StdioRpcMethod {
    Execute {
        args: Vec<String>,
        portable_data_dir: Option<PathBuf>,
    },
    RpcPing,
    RpcCancel {
        params: Value,
    },
    Conversation {
        operation: String,
        params: Value,
        portable_data_dir: Option<PathBuf>,
    },
    ClientConversation {
        params: Value,
        portable_data_dir: Option<PathBuf>,
    },
    StrategyExecute {
        params: Value,
        portable_data_dir: Option<PathBuf>,
    },
    Selection {
        request: SelectionRequest,
        portable_data_dir: Option<PathBuf>,
    },
    Catalog {
        operation: String,
        params: Value,
        portable_data_dir: Option<PathBuf>,
    },
    StateGet {
        request: Value,
        portable_data_dir: Option<PathBuf>,
    },
    StateSet {
        request: Value,
        portable_data_dir: Option<PathBuf>,
    },
    Shutdown {
        params: Value,
    },
    DataHomeRelocate {
        params: Value,
    },
    DataHomeStatus,
    DataHomeRecover {
        params: Value,
    },
    DataHomeCleanup {
        params: Value,
    },
    UpdateCommand {
        args: Vec<String>,
    },
    TargetsScan {
        params: Value,
    },
    TargetsAdd {
        params: Value,
    },
    GatewayCredentialsCreate {
        params: Value,
    },
    GatewayCredentialsUpdate {
        params: Value,
    },
}

/// A parsed JSON-RPC 2.0 request. `id` is the string form of the JSON-RPC id
/// (numbers are stringified). Empty string means notification (no response).
/// `workflow_id` is a legacy field kept for internal compatibility.
#[derive(Debug)]
pub struct StdioRpcRequest {
    pub id: String,
    pub workflow_id: String,
    pub method: StdioRpcMethod,
    /// The original JSON value of the request id, preserving its type for
    /// JSON-RPC 2.0 response encoding. `None` for notifications.
    pub json_id: Option<Value>,
    pub lane: StdioRpcFrameLane,
}

/// JSON-RPC 2.0 error codes.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const APPLICATION_ERROR: i64 = -32000;

#[derive(Debug)]
pub struct StdioRpcRequestError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
    /// The original JSON value of the id for response encoding.
    pub json_id: Value,
}
