use super::*;
use lico::ffi::generated::client_error::ClientError;
use serde_json::Value;

#[path = "error/cases.rs"]
mod cases;

#[test]
fn typed_client_error_metadata_survives_command_and_terminal_rpc_frames() {
    for (index, expected) in cases::expected_errors().into_iter().enumerate() {
        let error: ClientError = serde_json::from_value(expected.clone()).unwrap();
        let request_id = format!("request-{index}");
        let json_id = Value::String(request_id.clone());

        // Application error frame (JSON-RPC 2.0, code -32000, data = ClientError)
        let writer = Arc::new(StdioRpcWriter::new(Vec::new()));
        write_rpc_client_error(writer.ordered(), &json_id, &error).unwrap();
        let frame: Value =
            serde_json::from_slice(&recover_stdio_rpc_writer(writer).unwrap()).unwrap();
        assert_eq!(frame["jsonrpc"], "2.0");
        assert_eq!(frame["id"], json_id);
        assert_eq!(frame["error"]["code"], -32000);
        assert_eq!(frame["error"]["data"], expected);

        // Terminal streaming error frame carries the same metadata.
        let terminal_writer = Arc::new(StdioRpcWriter::new(Vec::new()));
        write_stdio_rpc_terminal_error(
            terminal_writer.stream(),
            &request_id,
            "workflow-1",
            1,
            &error,
        )
        .unwrap();
        let terminal: Value =
            serde_json::from_slice(&recover_stdio_rpc_writer(terminal_writer).unwrap()).unwrap();
        assert_eq!(terminal["jsonrpc"], "2.0");
        assert_eq!(terminal["error"]["code"], -32000);
        assert_eq!(terminal["error"]["data"], expected);
    }
}
