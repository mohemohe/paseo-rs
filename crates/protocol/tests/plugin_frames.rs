use paseo_protocol::binary_frames::*;

#[test]
fn upstream_vectors() {
    let event = encode_plugin_event_frame("sub-1", &[9, 8, 7]).unwrap();
    assert_eq!(event, b"\x20\x05sub-1\x09\x08\x07");
    assert_eq!(
        decode_plugin_frame(&event).unwrap(),
        PluginFrame::Event {
            subscription_id: "sub-1",
            payload: &[9, 8, 7]
        }
    );
    let output = encode_plugin_output_frame("req-1", &[1, 2, 3, 4]).unwrap();
    assert_eq!(output, b"\x21\x05req-1\x01\x02\x03\x04");
    let PluginFrame::Output {
        request_id,
        payload,
    } = decode_plugin_frame(&output).unwrap()
    else {
        panic!()
    };
    assert_eq!(request_id, "req-1");
    assert!(std::ptr::eq(payload, &output[7..]));
    let input = encode_plugin_input_frame("req-2", "uploads", "upload.store", &[5, 6]).unwrap();
    let header = br#"{"pluginId":"uploads","method":"upload.store"}"#;
    assert_eq!(
        input,
        [
            b"\x22\x05req-2".as_slice(),
            &u16::try_from(header.len()).unwrap().to_be_bytes(),
            header,
            &[5, 6]
        ]
        .concat()
    );
    assert_eq!(
        decode_plugin_frame(&input).unwrap(),
        PluginFrame::Input {
            request_id: "req-2",
            plugin_id: "uploads".into(),
            method: "upload.store".into(),
            payload: &[5, 6]
        }
    );
}

#[test]
fn limits_and_malformed_frames() {
    assert_eq!(
        MAX_PLUGIN_PAYLOAD_BYTES + 259 + 2 + 255 + 2 + 65535,
        100 * 1024 * 1024
    );
    assert_eq!(encode_plugin_event_frame("あ", &[]).unwrap()[1], 3);
    assert!(encode_plugin_output_frame("", &[]).is_err());
    assert!(encode_plugin_output_frame(&"a".repeat(255), &[]).is_ok());
    assert!(encode_plugin_output_frame(&"é".repeat(128), &[]).is_err());
    assert!(encode_plugin_input_frame("r", "p", &"a".repeat(65536), &[]).is_err());
    for bad in [
        &[0x20][..],
        &[0x20, 9, 1],
        &[0x21, 0],
        &[0x21, 1, 255],
        &[0x11, 1, 65],
        &[0x22, 1, 65, 0, 40],
        b"\x22\x01A\x00\x02{}",
        b"\x22\x01A\x00\x01{",
    ] {
        assert!(decode_plugin_frame(bad).is_err());
    }
}
