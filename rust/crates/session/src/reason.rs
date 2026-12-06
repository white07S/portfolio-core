//! Reasons: why a session ended, why a message was rejected, why a frame could not be read.
//! Each has a stable snake_case name for the wire and for records.

use std::fmt;

macro_rules! named {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text,)+
                }
            }

            #[must_use]
            pub fn parse(raw: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|r| r.as_str() == raw)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

named! {
    /// Why a session ended. Sent in Logout (Text, 58) and reported in `Lost`.
    LogoutReason {
        Shutdown => "shutdown",
        HeartbeatTimeout => "heartbeat_timeout",
        LogonTimeout => "logon_timeout",
        LogoutTimeout => "logout_timeout",
        SequenceError => "sequence_error",
        /// Every sequence number of this connection is used; a new Logon starts again at 1.
        SequenceExhausted => "sequence_exhausted",
        StaleSendingTime => "stale_sending_time",
        ProtocolError => "protocol_error",
        /// The connection ended without a Logout (peer crashed, reset or was killed).
        Disconnected => "disconnected",
    }
}

impl LogoutReason {
    /// An orderly, announced stop (as opposed to a failure).
    #[must_use]
    pub fn is_planned(self) -> bool {
        matches!(self, Self::Shutdown)
    }
}

named! {
    /// Why a message was refused. Sent in Reject (373).
    RejectReason {
        /// The frame could not be decoded.
        Malformed => "malformed",
        StaleSendingTime => "stale_sending_time",
        WrongSender => "wrong_sender",
        WrongTarget => "wrong_target",
        /// A value is well formed but not acceptable here, such as a heartbeat outside the range.
        ValueOutOfRange => "value_out_of_range",
        /// A valid message that this phase does not allow.
        NotExpected => "not_expected",
    }
}

named! {
    /// Why an inbound frame is not a message. Framing reasons come from the transport, the
    /// others from the codec; either way the session refuses the frame and ends.
    Garbled {
        /// Longer than the transport's line limit.
        TooLong => "too_long",
        /// Objects and arrays nested deeper than the codec's limit.
        TooDeep => "too_deep",
        /// The stream ended inside a frame.
        Truncated => "truncated",
        NotUtf8 => "not_utf8",
        /// Not a JSON object.
        NotAnObject => "not_an_object",
        DuplicateField => "duplicate_field",
        MissingField => "missing_field",
        UnknownField => "unknown_field",
        WrongType => "wrong_type",
        OutOfRange => "out_of_range",
        UnknownMsgType => "unknown_msg_type",
        InvalidCompId => "invalid_comp_id",
        /// A Logon without ResetSeqNumFlag (141) = Y.
        ResetFlagNotSet => "reset_flag_not_set",
        UnknownReason => "unknown_reason",
        /// The application's decoder does not know this application message type.
        UnknownAppMsgType => "unknown_app_msg_type",
        /// The application's decoder refused the payload.
        InvalidAppPayload => "invalid_app_payload",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_parse_back() {
        fn check<T: Copy + PartialEq + fmt::Debug>(
            all: &[T],
            name: fn(T) -> &'static str,
            parse: fn(&str) -> Option<T>,
        ) {
            for &r in all {
                assert_eq!(parse(name(r)), Some(r), "{r:?}");
            }
            let mut names: Vec<_> = all.iter().map(|&r| name(r)).collect();
            names.sort_unstable();
            names.dedup();
            assert_eq!(names.len(), all.len());
        }
        check(LogoutReason::ALL, LogoutReason::as_str, LogoutReason::parse);
        check(RejectReason::ALL, RejectReason::as_str, RejectReason::parse);
        check(Garbled::ALL, Garbled::as_str, Garbled::parse);
        assert_eq!(LogoutReason::parse("other"), None);
    }
}
