//! Feeds arbitrary bytes to the line decoder, as the transport would: at most one line, which
//! must be UTF-8. The decoder must never panic, and whatever it accepts must survive a round
//! trip through the encoder, unless its application payload exceeds the encoder's budget (the
//! decoder accepts any payload that fits the line).
#![no_main]

use libfuzzer_sys::fuzz_target;
use session_uds::{AppCodec, AppDecodeError, AppMsgType, EncodeError, decode, encode};

/// An application whose message is its raw payload text, so the fuzzer reaches `"app"`.
struct Raw;

impl AppCodec for Raw {
    type Msg = String;

    fn msg_type(&self, _: &String) -> AppMsgType {
        match AppMsgType::new("UR") {
            Ok(t) => t,
            Err(e) => panic!("{e}"),
        }
    }

    fn encode(&self, msg: &String) -> String {
        msg.clone()
    }

    fn decode(&self, _: &AppMsgType, payload: &str) -> Result<String, AppDecodeError> {
        Ok(payload.to_owned())
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(line) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(msg) = decode(&Raw, line) {
        match encode(&Raw, &msg) {
            Ok(again) => assert_eq!(decode(&Raw, &again), Ok(msg)),
            Err(EncodeError::PayloadTooLong { .. }) => {}
            Err(e) => panic!("a decoded message must encode: {e}"),
        }
    }
});
