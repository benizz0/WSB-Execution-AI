//! Frame encoding / decoding tests (pure, no I/O).

use wsb_core::protocol::*;

fn sample() -> Frame {
    Frame::new(MessageType::Stdout, 42, (0..=255u8).collect())
}

#[test]
fn round_trip_all_types() {
    let types = [
        MessageType::Hello,
        MessageType::Heartbeat,
        MessageType::Rotate,
        MessageType::RotateRequest,
        MessageType::Exec,
        MessageType::Stdin,
        MessageType::Stdout,
        MessageType::Stderr,
        MessageType::Exit,
        MessageType::Kill,
        MessageType::StdinEof,
        MessageType::Shutdown,
        MessageType::Error,
    ];
    for t in types {
        let f = Frame::new(t, 7, vec![1, 2, 3]);
        let bytes = f.encode(DEFAULT_MAX_PAYLOAD).unwrap();
        assert_eq!(bytes.len(), HEADER_LEN + 3);
        let (g, used) = Frame::try_decode(&bytes, DEFAULT_MAX_PAYLOAD)
            .unwrap()
            .unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(f, g);
    }
}

#[test]
fn header_layout_is_little_endian_and_explicit() {
    let f = Frame::new(MessageType::Exec, 0x0102_0304, vec![0xAA; 5]);
    let b = f.encode(DEFAULT_MAX_PAYLOAD).unwrap();
    assert_eq!(&b[0..4], b"WSBB");
    assert_eq!(b[4], 1); // version
    assert_eq!(b[5], 0x10); // Exec
    assert_eq!(&b[6..8], &[0, 0]); // flags
    assert_eq!(&b[8..12], &[0x04, 0x03, 0x02, 0x01]); // stream id LE
    assert_eq!(&b[12..16], &[5, 0, 0, 0]); // payload length LE
}

#[test]
fn binary_payload_is_preserved() {
    let f = sample();
    let b = f.encode(DEFAULT_MAX_PAYLOAD).unwrap();
    let (g, _) = Frame::try_decode(&b, DEFAULT_MAX_PAYLOAD).unwrap().unwrap();
    assert_eq!(g.payload, (0..=255u8).collect::<Vec<_>>());
}

#[test]
fn partial_frames_need_more_data() {
    let b = sample().encode(DEFAULT_MAX_PAYLOAD).unwrap();
    for cut in 0..b.len() {
        assert_eq!(
            Frame::try_decode(&b[..cut], DEFAULT_MAX_PAYLOAD).unwrap(),
            None,
            "cut at {cut}"
        );
    }
    // Two frames back to back.
    let mut two = b.clone();
    two.extend_from_slice(&b);
    let (_, used) = Frame::try_decode(&two, DEFAULT_MAX_PAYLOAD)
        .unwrap()
        .unwrap();
    assert_eq!(used, b.len());
}

#[test]
fn bad_magic_is_rejected_early() {
    assert!(matches!(
        Frame::try_decode(b"XS", DEFAULT_MAX_PAYLOAD),
        Err(FrameError::BadMagic(_))
    ));
    let mut b = sample().encode(DEFAULT_MAX_PAYLOAD).unwrap();
    b[0] = b'X';
    assert!(matches!(
        Frame::try_decode(&b, DEFAULT_MAX_PAYLOAD),
        Err(FrameError::BadMagic(_))
    ));
}

#[test]
fn unknown_type_is_rejected() {
    let mut b = sample().encode(DEFAULT_MAX_PAYLOAD).unwrap();
    b[5] = 0x77;
    assert_eq!(
        Frame::try_decode(&b, DEFAULT_MAX_PAYLOAD),
        Err(FrameError::UnknownMessageType(0x77))
    );
}

#[test]
fn incompatible_version_is_rejected() {
    let mut b = sample().encode(DEFAULT_MAX_PAYLOAD).unwrap();
    b[4] = 2;
    assert_eq!(
        Frame::try_decode(&b, DEFAULT_MAX_PAYLOAD),
        Err(FrameError::UnsupportedVersion(2))
    );
}

#[test]
fn reserved_flags_are_rejected() {
    let mut b = sample().encode(DEFAULT_MAX_PAYLOAD).unwrap();
    b[6] = 1;
    assert_eq!(
        Frame::try_decode(&b, DEFAULT_MAX_PAYLOAD),
        Err(FrameError::ReservedFlags(1))
    );
}

#[test]
fn excessive_length_rejected_before_payload_arrives() {
    // Only the header is present, claiming 4 GiB: must fail immediately
    // (no allocation based on the untrusted length).
    let h = Header {
        version: 1,
        msg_type: MessageType::Stdout,
        flags: 0,
        stream_id: 1,
        payload_len: u32::MAX,
    };
    let r = Frame::try_decode(&h.encode(), DEFAULT_MAX_PAYLOAD);
    assert!(matches!(r, Err(FrameError::PayloadTooLarge { .. })));
    // Encoding refuses oversized payloads too.
    let big = Frame::new(MessageType::Stdout, 1, vec![0; 2048]);
    assert!(big.encode(1024).is_err());
}

#[test]
fn version_negotiation() {
    assert_eq!(negotiate_version(1, 1), Some(1));
    assert_eq!(negotiate_version(1, 9), Some(1));
    assert_eq!(negotiate_version(2, 3), None);
    assert!(Hello::decode(&[3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err()); // min > max
}

#[test]
fn hello_round_trip() {
    let h = Hello {
        min_version: 1,
        max_version: 1,
        selected_version: 1,
        pid: 1234,
        max_payload: DEFAULT_MAX_PAYLOAD,
        info: "computer=X".into(),
    };
    assert_eq!(Hello::decode(&h.encode()).unwrap(), h);
    assert!(Hello::decode(&[1, 1]).is_err());
}

#[test]
fn exec_round_trip_and_validation() {
    let r = ExecRequest {
        mode: ExecMode::Direct,
        timeout_ms: 5000,
        cwd: Some(r"C:\work dir".into()),
        args: vec!["prog.exe".into(), "a b".into(), "\"q\"".into(), "é".into()],
    };
    assert_eq!(ExecRequest::decode(&r.encode()).unwrap(), r);

    // Shell mode with several args is invalid.
    let bad = ExecRequest {
        mode: ExecMode::Cmd,
        timeout_ms: 0,
        cwd: None,
        args: vec!["a".into(), "b".into()],
    };
    assert!(ExecRequest::decode(&bad.encode()).is_err());

    // Truncated / trailing bytes / unknown mode / NUL.
    let enc = r.encode();
    assert!(ExecRequest::decode(&enc[..enc.len() - 1]).is_err());
    let mut trailing = enc.clone();
    trailing.push(0);
    assert!(ExecRequest::decode(&trailing).is_err());
    let mut mode = enc.clone();
    mode[0] = 9;
    assert!(ExecRequest::decode(&mode).is_err());
    let nul = ExecRequest {
        mode: ExecMode::Cmd,
        timeout_ms: 0,
        cwd: None,
        args: vec!["a\0b".into()],
    };
    assert!(ExecRequest::decode(&nul.encode()).is_err());

    // String length beyond the payload must not panic nor allocate.
    let mut huge = vec![2u8, 0, 1, 0, 0, 0, 0, 0];
    huge.extend_from_slice(&0u32.to_le_bytes()); // cwd ""
    huge.extend_from_slice(&u32::MAX.to_le_bytes()); // arg length
    assert!(ExecRequest::decode(&huge).is_err());
}

#[test]
fn exit_and_error_round_trip() {
    let e = ExitStatus {
        code: -1073741510,
        reason: ExitReason::Killed,
    };
    assert_eq!(ExitStatus::decode(&e.encode()).unwrap(), e);
    assert!(ExitStatus::decode(&[0, 0, 0, 0, 99]).is_err());
    let p = ErrorPayload::new(ErrorCode::TransportLimit, "full");
    assert_eq!(ErrorPayload::decode(&p.encode()).unwrap(), p);
}

#[test]
fn rotate_round_trip_and_validation() {
    let r = Rotate { segment: 3 };
    let p = r.encode();
    assert_eq!(p, 3u64.to_le_bytes());
    assert_eq!(Rotate::decode(&p).unwrap(), r);
    // Segment 0 is the first pair: nothing ever rotates back to it.
    assert!(Rotate::decode(&0u64.to_le_bytes()).is_err());
    assert!(Rotate::decode(&[1, 0, 0]).is_err());
    let mut long = p.clone();
    long.push(0);
    assert!(Rotate::decode(&long).is_err());
    assert_eq!(ErrorCode::from_u16(10), ErrorCode::RotationFailed);
    assert_eq!(MessageType::from_u8(0x03), Some(MessageType::Rotate));
    assert_eq!(MessageType::from_u8(0x04), Some(MessageType::RotateRequest));
}
