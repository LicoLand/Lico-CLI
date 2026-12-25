use super::*;

#[test]
fn acp_probe_rejects_relative_working_directory_before_launch() {
    let driver = AcpDriverSpec::new("test-acp", &["acp"]);
    let failure = probe_acp(driver, "unused", Path::new("relative"), 10, Some(16), 16).unwrap_err();
    assert_eq!(failure.code, "acp_working_directory_invalid");
}

#[test]
fn acp_capabilities_are_decoded_from_a_bounded_initialize_frame() {
    use super::super::events::TransportEvent;
    use std::io::Cursor;
    use std::sync::mpsc;

    crate::test_support::ensure();
    let parser = super::super::parser_port::parser_for(crate::test_support::TEST_ACP);
    let input = acp::encode_json_line(&initialize_response(true, false)).unwrap();
    let (sender, receiver) = mpsc::sync_channel(ACP_EVENT_CHANNEL_CAPACITY);
    read_protocol_messages(Cursor::new(input), Some(1024), sender);
    let TransportEvent::Frame(line) = receiver.recv().unwrap() else {
        panic!("expected an initialize frame")
    };
    assert!(
        (parser.initialize_response)(&line, SESSION_REQUEST_ID)
            .unwrap()
            .is_none()
    );
    let response = (parser.initialize_response)(&line, INITIALIZE_REQUEST_ID)
        .unwrap()
        .unwrap();
    let probe = CapabilityProbe::from_initialize(&response);
    assert_eq!(probe.protocol_version, Some(1));
    assert!(probe.load_session);
    assert!(probe.image_prompts);
    assert!(!probe.resume_session);
}
