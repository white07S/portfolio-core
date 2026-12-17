//! How a full configuration opens its books: what loading refuses, and what the manifest names.

use std::fs;

use journal::{Codec, Limits};
use serde_json::{Value, json};

use super::{Config, ConfigError, tests::with_examples};
use crate::{AdoptionsFaultKind, AdoptionsStartError};

const HEADER: &str = "evidence,instrument,quantity,cost,owner\n";
const HELD: &str = "opening-1,ACME,10,12.50,1\nopening-1,ACME,5,13,1\n";
const OTHER: &str = "opening-2,ACME,3,11,1\n";

fn full() -> Value {
    serde_json::from_str(include_str!("../../examples/full.json")).unwrap()
}

fn load(document: &Value) -> Result<Config, ConfigError> {
    Config::from_document(&serde_json::to_vec(document).unwrap())
}

/// The full example, loaded with these rows as its adoptions file.
fn with_rows(rows: &str) -> Result<Config, ConfigError> {
    fs::write("adoptions.csv", format!("{HEADER}{rows}")).unwrap();
    load(&full())
}

fn encoded(config: &Config) -> String {
    let codec = Codec::new(Limits::new(256, 1_048_576, 1).unwrap());
    let mut bytes = vec![0; codec.limits().manifest_bytes()];
    let size = codec.encode_manifest(&config.manifest, &mut bytes).unwrap();
    bytes.truncate(size);
    String::from_utf8(bytes).unwrap()
}

fn refused(kind: AdoptionsFaultKind, row: u64) -> ConfigError {
    ConfigError::Adoptions(AdoptionsStartError::Refused { kind, row: Some(row) })
}

#[test]
fn loading_refuses_an_opening_the_books_cannot_take() {
    with_examples(|| {
        let mut document = full();
        document["portfolio"]["books"][0]["opening_cash"][0]["amount"] = json!("ten thousand");
        let error = load(&document).err().unwrap();
        assert!(
            matches!(&error, ConfigError::Document(at) if at.contains("opening_cash")),
            "{error}"
        );

        assert_eq!(
            with_rows("opening-1,ACME,10,12.50,2\n").err(),
            Some(ConfigError::Invalid("adoptions.owner/strategy.registrations"))
        );
        assert_eq!(
            with_rows("opening-1,ACME,10.5,12.50,1\n").err(),
            Some(refused(AdoptionsFaultKind::NotAdoptable, 2))
        );
        let error = with_rows(&format!("{HELD}opening-2,ACME,many,11,1\n"))
            .err()
            .unwrap();
        assert_eq!(error, refused(AdoptionsFaultKind::BadQuantity, 4));
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("many") && !shown.contains("opening-2"), "{shown}");

        fs::remove_file("adoptions.csv").unwrap();
        assert_eq!(
            load(&full()).err(),
            Some(ConfigError::Adoptions(AdoptionsStartError::Refused {
                kind: AdoptionsFaultKind::Missing,
                row: None
            }))
        );
    });
}

#[test]
fn opening_cash_has_one_book_each_and_one_scale_per_currency() {
    with_examples(|| {
        let mut zero = full();
        zero["portfolio"]["books"][0]["opening_cash"] = json!([
            {"currency": "USD", "scale": 2, "amount": "0"},
            {"currency": "EUR", "scale": 2, "amount": "0"}
        ]);
        load(&zero).unwrap();

        let mut repeated = full();
        let books = repeated["portfolio"]["books"].as_array_mut().unwrap();
        books.push(books[0].clone());
        assert!(load(&repeated).is_err());

        for (pointer, setting) in [
            (
                "/portfolio/books/0/opening_cash/0/scale",
                "portfolio.books.opening_cash.scale",
            ),
            (
                "/risk/policies/0/max_order_notional/0/scale",
                "risk.policies.notional.scale",
            ),
        ] {
            let mut document = full();
            *document.pointer_mut(pointer).unwrap() = json!(3);
            assert_eq!(load(&document).err(), Some(ConfigError::Invalid(setting)));
        }

        // A currency that only the two definitions state.
        let mut document = full();
        let definitions = document["node"]["instruments"][0]["definitions"]
            .as_array_mut()
            .unwrap();
        for (id, scale) in [("BETA", 2), ("GAMMA", 3)] {
            let mut definition = definitions[0].clone();
            definition["id"] = json!(id);
            definition["currency"] = json!("GBP");
            definition["scale"] = json!(scale);
            definitions.push(definition);
        }
        assert_eq!(
            load(&document).err(),
            Some(ConfigError::Invalid(
                "node.instruments.definitions.currency/scale"
            ))
        );
    });
}

#[test]
fn the_manifest_hashes_opening_instants_including_explicit_unknowns() {
    with_examples(|| {
        let digest = |config: Config| {
            let manifest: Value = serde_json::from_str(&encoded(&config)).unwrap();
            serde_json::from_value::<[u8; 32]>(manifest["data"]["configuration"]["adoptions_sha256"].clone())
                .unwrap()
        };
        let with_time = |time: &str| {
            let csv = format!(
                "evidence,instrument,quantity,cost,owner,opened_at\n\
                opening-1,ACME,10,12.50,1,{time}\nopening-1,ACME,5,13,1,\n"
            );
            fs::write("adoptions.csv", csv).unwrap();
            digest(load(&full()).unwrap())
        };
        let unknown = digest(with_rows(HELD).unwrap());
        assert_eq!(unknown, with_time(""));
        let known = with_time("1970-01-01T01:00:00.123456789+01:00");
        assert_ne!(known, unknown);
        assert_eq!(known, with_time("1970-01-01T00:00:00.123456789Z"));
        assert_ne!(known, with_time("1970-01-01T00:00:00.123456790Z"));
    });
}

#[test]
fn the_manifest_names_the_adoptions_in_file_order() {
    with_examples(|| {
        let rows = format!("{HELD}{OTHER}");
        let config = with_rows(&rows).unwrap();
        assert_eq!(config.adoptions.len(), 2);
        assert!(encoded(&config).contains("\"adoptions_sha256\""));

        let same = with_rows(&format!("{HELD}{OTHER}").replace("10,12.50", "10.0,12.5")).unwrap();
        assert_eq!(same.manifest, config.manifest);
        assert_eq!(same.adoptions, config.adoptions);

        for (case, changed) in [
            ("changed", rows.replace("13,1", "14,1")),
            (
                "reordered lots",
                format!("opening-1,ACME,5,13,1\nopening-1,ACME,10,12.50,1\n{OTHER}"),
            ),
            ("reordered holdings", format!("{OTHER}{HELD}")),
            ("added", format!("{rows}opening-3,ACME,1,11,1\n")),
            ("removed", HELD.to_owned()),
        ] {
            assert_ne!(with_rows(&changed).unwrap().manifest, config.manifest, "{case}");
        }

        let mut without = full();
        without.as_object_mut().unwrap().remove("adoptions");
        without["portfolio"]["books"][0]["accounting_sources"]
            .as_array_mut()
            .unwrap()
            .retain(|source| source["kinds"] != json!(["adoption"]));
        for config in [
            load(&without).unwrap(),
            Config::from_document(include_bytes!("../../examples/minimal.json")).unwrap(),
        ] {
            assert!(!encoded(&config).contains("adoptions_sha256"));
        }
    });
}
