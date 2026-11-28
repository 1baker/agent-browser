use super::*;

fn golden() -> serde_json::Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../scripts/fixtures/authelia-private-pipe-v1.json"
    )))
    .unwrap()
}
fn bytes(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0);
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}
fn expected() -> Header {
    let j = golden();
    let h = &j["header"];
    Header {
        version: h["version"].as_str().unwrap().into(),
        original_context_digest: h["originalContextDigest"].as_str().unwrap().into(),
        attachment_binding_digest: h["attachmentBindingDigest"].as_str().unwrap().into(),
        original_deadline_ref: h["originalDeadlineRef"].as_str().unwrap().into(),
        peer_nonce: h["peerNonce"].as_str().unwrap().into(),
        direction: h["direction"].as_str().unwrap().into(),
        sequence: 1,
        reply_to: 0,
        operation: h["operation"].as_str().unwrap().into(),
        payload_length: 6,
    }
}
#[test]
fn actual_js_golden_is_decoded_and_native_encoding_matches_every_byte() {
    let fixture = golden();
    let raw = bytes(fixture["frameHex"].as_str().unwrap());
    let header = expected();
    let decoded = decode(&raw, &header).unwrap();
    assert!(decoded.header == header);
    assert_eq!(decoded.payload, b"PUBLIC");
    assert_eq!(encode(&header, b"PUBLIC").unwrap(), raw);
    use sha2::{Digest, Sha256};
    assert_eq!(
        format!("{:x}", Sha256::digest(&raw)),
        "dcf4f97e23a9cef50ecacc446d7de24a8f09aea2eae3e29b025a35ea900ae9ca"
    );
}

fn raw_golden() -> Vec<u8> {
    bytes(golden()["frameHex"].as_str().unwrap())
}

// Independent fixture surgery follows the frozen field-type/order contract;
// malformed bytes do not go through the subject serializer.
fn replace_text(frame: &[u8], selected: usize, replacement: &[u8]) -> Vec<u8> {
    let header_end = 4 + u32::from_be_bytes(frame[..4].try_into().unwrap()) as usize;
    let mut offset = 4;
    for index in 0..10 {
        if matches!(index, 6 | 7 | 9) {
            offset += 8;
            continue;
        }
        let prefix = offset;
        let len = u32::from_be_bytes(frame[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if index == selected {
            let mut out = frame[..prefix].to_vec();
            out.extend_from_slice(&(replacement.len() as u32).to_be_bytes());
            out.extend_from_slice(replacement);
            out.extend_from_slice(&frame[offset + len..]);
            let end = header_end - len + replacement.len();
            out[..4].copy_from_slice(&((end - 4) as u32).to_be_bytes());
            return out;
        }
        offset += len;
    }
    panic!("PUBLIC-fixture field must be text")
}

#[test]
fn every_expected_binding_field_is_checked_before_private_payload_return() {
    let raw = raw_golden();
    for index in 0..10 {
        let mut header = expected();
        match index {
            0 => header.version = "authelia-native-private/v1".into(),
            1 => header.original_context_digest = "d".repeat(64),
            2 => header.attachment_binding_digest = "d".repeat(64),
            3 => header.original_deadline_ref = "PUBLIC-other".into(),
            4 => header.peer_nonce = "d".repeat(64),
            5 => header.direction = "native-to-host".into(),
            6 => header.sequence = 2,
            7 => header.reply_to = 1,
            8 => header.operation = "PASSWORD_USE".into(),
            9 => header.payload_length = 5,
            _ => unreachable!(),
        }
        assert!(
            decode(&raw, &header).is_err(),
            "PUBLIC-binding index {index}"
        );
    }
}

#[test]
fn truncation_overflow_lengths_unknown_header_and_trailing_data_refuse() {
    let raw = raw_golden();
    let header = expected();
    for length in 0..raw.len() {
        assert!(decode(&raw[..length], &header).is_err());
    }
    let mut trailing = raw.clone();
    trailing.push(0);
    assert!(decode(&trailing, &header).is_err());
    for length in [0, u32::MAX, (MAX_HEADER + 1) as u32] {
        let mut bad = raw.clone();
        bad[..4].copy_from_slice(&length.to_be_bytes());
        assert!(decode(&bad, &header).is_err());
    }
    let mut field_overflow = raw.clone();
    field_overflow[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(decode(&field_overflow, &header).is_err());
    let end = 4 + u32::from_be_bytes(raw[..4].try_into().unwrap()) as usize;
    let mut extra = raw[..end].to_vec();
    extra.extend_from_slice(b"\0\0\0\x03NEW");
    extra.extend_from_slice(&raw[end..]);
    extra[..4].copy_from_slice(&((end - 4 + 7) as u32).to_be_bytes());
    assert!(decode(&extra, &header).is_err());
    assert!(decode(&vec![0; MAX_FRAME + 1], &header).is_err());
}

#[test]
fn malformed_utf8_is_not_repaired_and_bom_is_preserved() {
    let raw = raw_golden();
    let mut header = expected();
    header.original_deadline_ref = "\u{fffd}".into();
    for invalid in [
        &[0xff][..],
        &[0xc0, 0xaf],
        &[0xed, 0xa0, 0x80],
        &[0xf4, 0x90, 0x80, 0x80],
    ] {
        assert!(decode(&replace_text(&raw, 3, invalid), &header).is_err());
    }
    header.original_deadline_ref = "\u{feff}PUBLIC".into();
    let wire = encode(&header, b"PUBLIC").unwrap();
    assert_eq!(
        decode(&wire, &header).unwrap().header.original_deadline_ref,
        "\u{feff}PUBLIC"
    );
}

#[test]
fn deadline_limits_are_utf16_units_without_controls_or_normalization() {
    let mut header = expected();
    for text in ["\u{1d11e}".repeat(256), "\u{0800}".repeat(512)] {
        header.original_deadline_ref = text.clone();
        let wire = encode(&header, b"PUBLIC").unwrap();
        assert_eq!(
            decode(&wire, &header).unwrap().header.original_deadline_ref,
            text
        );
    }
    for text in [
        String::new(),
        "\u{1d11e}".repeat(257),
        "\u{0800}".repeat(513),
        "x".repeat(2049),
        "PUBLIC\0".into(),
        "PUBLIC\u{1f}".into(),
        "PUBLIC\u{7f}".into(),
        "PUBLIC\u{80}".into(),
        "PUBLIC\u{9f}".into(),
    ] {
        header.original_deadline_ref = text;
        assert!(encode(&header, b"PUBLIC").is_err());
    }
    header = expected();
    header.original_deadline_ref = "e\u{301}".into();
    let wire = encode(&header, b"PUBLIC").unwrap();
    header.original_deadline_ref = "\u{e9}".into();
    assert!(decode(&wire, &header).is_err());
}

#[test]
fn digests_version_and_closed_operations_refuse_invalid_native_snapshots() {
    for index in 0..6 {
        let mut header = expected();
        match index {
            0 => header.version = "ABPR1".into(),
            1 => header.original_context_digest = "A".repeat(64),
            2 => header.attachment_binding_digest = "b".repeat(63),
            3 => header.peer_nonce = "g".repeat(64),
            4 => header.direction = "host-to-host".into(),
            5 => header.operation = "EXEC".into(),
            _ => unreachable!(),
        }
        assert!(encode(&header, b"PUBLIC").is_err());
        assert!(decode(&raw_golden(), &header).is_err());
    }
    for (index, text) in [
        (0, "authelia-native-private/v1"),
        (1, "wrong"),
        (2, "wrong"),
        (4, "wrong"),
        (5, "host-to-host"),
        (8, "EXEC"),
    ] {
        assert!(decode(
            &replace_text(&raw_golden(), index, text.as_bytes()),
            &expected()
        )
        .is_err());
    }
}

#[test]
fn selected_operations_clock_directions_and_empty_open_body_are_exact() {
    for op in [
        "OPEN_ORIGINAL",
        "VALIDATE",
        "PASSWORD_USE",
        "FACTOR_ADMIT",
        "FACTOR_CURRENT",
        "CLOCK_READ",
        "FACTOR_USE",
        "TERMINAL_READ",
        "RECONCILE_READ",
        "CLOCK_SAMPLE_REQUEST",
        "CLOCK_SAMPLE_RESPONSE",
    ] {
        let mut header = expected();
        header.operation = op.into();
        if op == "CLOCK_SAMPLE_REQUEST" {
            header.direction = "native-to-host".into();
        }
        let body = if op == "OPEN_ORIGINAL" {
            &b""[..]
        } else {
            &b"PUBLIC"[..]
        };
        header.payload_length = body.len() as u64;
        assert_eq!(
            decode(&encode(&header, body).unwrap(), &header)
                .unwrap()
                .payload,
            body
        );
    }
    let mut header = expected();
    header.operation = "OPEN_ORIGINAL".into();
    assert!(encode(&header, b"PUBLIC").is_err());
    header.direction = "native-to-host".into();
    assert!(encode(&header, b"PUBLIC").is_ok());
    for (op, direction) in [
        ("CLOCK_SAMPLE_REQUEST", "host-to-native"),
        ("CLOCK_SAMPLE_RESPONSE", "native-to-host"),
    ] {
        header = expected();
        header.operation = op.into();
        header.direction = direction.into();
        assert!(encode(&header, b"PUBLIC").is_err());
    }
}

#[test]
fn all_u64_bits_are_preserved_and_frame_parse_is_not_replay_admission() {
    for value in [0, 1, (1u64 << 53) + 1, u64::MAX] {
        let mut header = expected();
        header.sequence = value;
        header.reply_to = value;
        let wire = encode(&header, b"PUBLIC").unwrap();
        for _ in 0..2 {
            let out = decode(&wire, &header).unwrap();
            assert_eq!(out.header.sequence, value);
            assert_eq!(out.header.reply_to, value);
        }
    }
}

#[test]
fn opaque_payload_bounds_and_copies_do_not_alias_inputs() {
    let mut header = expected();
    header.payload_length = MAX_BODY as u64;
    let body = vec![0xff; MAX_BODY];
    assert_eq!(
        decode(&encode(&header, &body).unwrap(), &header)
            .unwrap()
            .payload,
        body
    );
    header.payload_length = (MAX_BODY + 1) as u64;
    assert!(encode(&header, &vec![0; MAX_BODY + 1]).is_err());
    header.payload_length = u64::MAX;
    assert!(encode(&header, b"PUBLIC").is_err());
    header = expected();
    assert!(encode(&header, b"WRONG").is_err());
    let mut body = b"PUBLIC".to_vec();
    let mut wire = encode(&header, &body).unwrap();
    body.fill(b'X');
    let mut out = decode(&wire, &header).unwrap();
    wire.fill(0);
    assert_eq!(out.payload, b"PUBLIC");
    out.payload.fill(b'Y');
    assert_eq!(body, b"XXXXXX");
    let wire = encode(&header, &[0xff, 0, 0x80, 0xfe, 0, 0x81]).unwrap();
    assert_eq!(
        decode(&wire, &header).unwrap().payload,
        &[0xff, 0, 0x80, 0xfe, 0, 0x81]
    );
}

#[test]
fn failure_text_and_debug_never_include_wire_body_header_or_cause() {
    let mut header = expected();
    header.original_deadline_ref = "PUBLIC-invalid\0context".into();
    let error = encode(&header, b"PUBLIC").err().unwrap();
    assert_eq!(format!("{error}"), "PRIVATE_PIPE_FRAME_HELD");
    assert_eq!(format!("{error:?}"), "PRIVATE_PIPE_FRAME_HELD");
    assert!(std::error::Error::source(&error).is_none());
    let error = decode(b"PUBLIC-invalid-body", &expected()).err().unwrap();
    assert_eq!(format!("{error}"), "PRIVATE_PIPE_FRAME_HELD");
}
