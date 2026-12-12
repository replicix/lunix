//! Tests of the M16 additions to the control protocol.

use super::*;

const NEW_CODES: [(ErrorCode, &str, u8); 7] = [
    (ErrorCode::Unsupported, "unsupported", 2),
    (ErrorCode::BucketUnreachable, "bucket_unreachable", 8),
    (ErrorCode::LeaseHeld, "lease_held", 9),
    (ErrorCode::LeaseStale, "lease_stale", 6),
    (ErrorCode::EpochBelowPin, "epoch_below_pin", 6),
    (ErrorCode::BackendNotConfigured, "backend_not_configured", 2),
    (ErrorCode::ClockSkew, "clock_skew", 2),
];

#[test]
fn new_error_codes_round_trip_and_map_to_exit_codes() {
    for (code, name, exit) in NEW_CODES {
        let v = serde_json::to_value(code).expect("serialise code");
        assert_eq!(v, serde_json::json!(name));
        let back: ErrorCode = serde_json::from_value(v).expect("parse code");
        assert_eq!(back, code);
        assert_eq!(code.exit_code(), exit, "{name}");
        let frame = ResponseFrame::err(7, CtlError::new(code, "m"));
        let bytes = to_payload(&frame).expect("encode frame");
        let again: ResponseFrame = from_payload(&bytes).expect("decode frame");
        assert_eq!(again, frame);
    }
}

/// What an old client sees: its `ErrorCode` has `#[serde(other)] Unknown`, so a
/// code it lacks decodes as `Unknown` (exit 1).
#[test]
fn an_old_decoder_reads_a_new_code_as_unknown() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum OldCode {
        Busy,
        #[serde(other)]
        Unknown,
    }
    for (_, name, _) in NEW_CODES {
        let old: OldCode = serde_json::from_value(serde_json::json!(name)).expect("old decode");
        assert_eq!(old, OldCode::Unknown, "{name}");
    }
    let known: OldCode = serde_json::from_value(serde_json::json!("busy")).expect("old decode");
    assert_eq!(known, OldCode::Busy);
    // And this crate's own `Unknown` stays the last, catching variant.
    let f: ErrorCode = serde_json::from_value(serde_json::json!("from_the_future")).expect("parse");
    assert_eq!(f, ErrorCode::Unknown);
}
