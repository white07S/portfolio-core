//! Each kind of id: its capacity, its size, its refusals and its two text forms.

use std::collections::{BTreeSet, HashSet};

use ids::{
    AccountId, ClientOrderId, CommandId, EvidenceId, ExecutionId, FeeId, InstrumentId, InvalidId, MovementId,
    VenueId, VenueOrderId,
};
use proptest::prelude::*;

macro_rules! kind {
    ($module:ident, $id:ident, $capacity:literal) => {
        mod $module {
            use super::*;

            #[test]
            fn size_is_pinned() {
                assert_eq!(size_of::<$id>(), $capacity + 1);
            }

            #[test]
            fn refuses_what_does_not_fit() {
                assert_eq!($id::new(""), Err(InvalidId::Empty));
                let full = "a".repeat($capacity);
                assert_eq!($id::new(&full).unwrap().as_str(), full);
                assert_eq!(
                    $id::new("a".repeat($capacity + 1)),
                    Err(InvalidId::TooLong {
                        len: $capacity + 1,
                        max: $capacity
                    })
                );
                for bad in ["a b", " ", "a\n", "a\0", "a\u{7f}", "é"] {
                    assert_eq!($id::new(bad), Err(InvalidId::BadCharacter), "{bad:?}");
                }
            }

            #[test]
            fn json_refuses_what_does_not_fit() {
                let long = format!("\"{}\"", "a".repeat($capacity + 1));
                for json in [long.as_str(), r#""""#, r#""a b""#, "1", "null"] {
                    assert!(serde_json::from_str::<$id>(json).is_err(), "{json}");
                }
            }

            proptest! {
                #[test]
                fn round_trips_through_text_and_json(raw in concat!("[!-~]{1,", $capacity, "}")) {
                    let id = $id::new(&raw).unwrap();
                    prop_assert_eq!(id.as_str(), &raw);
                    prop_assert_eq!(id.to_string(), raw.clone());
                    prop_assert_eq!($id::new(id.as_str()), Ok(id));

                    let json = serde_json::to_string(&id).unwrap();
                    prop_assert_eq!(&json, &serde_json::to_string(&raw).unwrap());
                    prop_assert_eq!(serde_json::from_str::<$id>(&json).unwrap(), id);
                    let value = serde_json::to_value(id).unwrap();
                    prop_assert_eq!(serde_json::from_value::<$id>(value).unwrap(), id);
                }

                #[test]
                fn compares_and_hashes_as_its_text(a in "[!-~]{1,4}", b in "[!-~]{1,4}") {
                    let (x, y) = ($id::new(&a).unwrap(), $id::new(&b).unwrap());
                    prop_assert_eq!(x.cmp(&y), a.cmp(&b));
                    prop_assert_eq!(x == y, a == b);
                    prop_assert_eq!(HashSet::from([x, y]).len(), BTreeSet::from([a, b]).len());
                }
            }
        }
    };
}

kind!(execution, ExecutionId, 64);
kind!(fee, FeeId, 64);
kind!(movement, MovementId, 64);
kind!(evidence, EvidenceId, 64);
kind!(venue_order, VenueOrderId, 64);
kind!(account, AccountId, 32);
kind!(instrument, InstrumentId, 32);
kind!(venue, VenueId, 32);
kind!(client_order, ClientOrderId, 36);
kind!(command, CommandId, 36);
