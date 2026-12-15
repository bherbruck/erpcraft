//! Labels, help and refusals in the reader's language. English is what
//! the code says, and is required: every text the registry describes is
//! written out. Other languages are contributed as catalogues
//! (`i18n/<locale>.json` beside each module) and may be incomplete: what a
//! catalogue lacks is reported here, never failed, and shown in English.
//! And /api/meta answers in the language asked for, English otherwise.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use serde_json::Value;

/// Every translatable text of a description: labels, plurals, help,
/// refusals and the titles of fields, wherever they are.
fn texts<'a>(value: &'a Value, key: Option<&str>, out: &mut Vec<(String, &'a Value)>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                texts(v, Some(k), out);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| texts(v, key, out)),
        _ => {
            if let Some(key @ ("label" | "plural" | "help" | "refusal")) = key {
                out.push((key.to_owned(), value));
            }
        }
    }
}

#[tokio::test]
async fn every_text_is_written_in_english() {
    let t = TestApp::start().await;
    let (status, meta) = t.get(&t.admin, "/api/meta").await;
    assert_eq!(status, StatusCode::OK);
    let mut all = vec![];
    texts(&meta, None, &mut all);
    assert!(all.len() > 1000, "the registry was not described: {}", all.len());
    let empty: Vec<&String> = all
        .iter()
        .filter(|(key, v)| {
            // Help is optional (null); a label is not.
            !(v.is_null() && key == "help") && v.as_str().is_none_or(|s| s.trim().is_empty())
        })
        .map(|(key, _)| key)
        .collect();
    assert!(empty.is_empty(), "{} texts are empty: {empty:?}", empty.len());
    t.stop().await;
}

/// How much of the registry each contributed language covers: printed for
/// its translators, never failed (`cargo test --test translations -- \
/// --nocapture coverage`). With `ERPCRAFT_MISSING_LABELS=<path>`, what
/// each lacks is written to `<path>.<locale>` as JSON.
#[tokio::test]
async fn coverage_of_each_language_is_reported() {
    let t = TestApp::start().await;
    let (status, meta) = t.get(&t.admin, "/api/meta").await;
    assert_eq!(status, StatusCode::OK);
    let catalogues = t.kernel.registry().catalogues();
    for locale in catalogues.locales() {
        let missing = catalogues.missing(&meta, locale);
        println!(
            "{locale}: {} texts lack a translation; add them to the module's i18n/{locale}.json \
             (or the kernel's, for a term several modules share)",
            missing.len()
        );
        for (module, text) in missing.iter().take(40) {
            println!("  {module}: {text:?}");
        }
        if let Ok(path) = std::env::var("ERPCRAFT_MISSING_LABELS") {
            let rows: Vec<_> = missing.iter().map(|(m, t)| serde_json::json!([m, t])).collect();
            std::fs::write(
                format!("{path}.{locale}"),
                serde_json::to_string_pretty(&rows).unwrap(),
            )
            .unwrap();
        }
    }
    t.stop().await;
}

fn entity<'a>(meta: &'a Value, name: &str) -> &'a Value {
    meta["entities"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap()
}

fn doc_type<'a>(meta: &'a Value, name: &str) -> &'a Value {
    meta["doc_types"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap()
}

#[tokio::test]
async fn meta_answers_in_the_language_asked_for() {
    let t = TestApp::start().await;
    // By parameter.
    let (_, de) = t.get(&t.admin, "/api/meta?locale=de").await;
    assert_eq!(de["locale"], "de");
    assert_eq!(entity(&de, "customer")["label"], "Debitor");
    assert_eq!(entity(&de, "vendor")["label"], "Kreditor");
    assert_eq!(doc_type(&de, "sales_delivery")["label"], "Lieferschein");
    assert_eq!(doc_type(&de, "purchase_receipt")["label"], "Wareneingang");
    assert_eq!(doc_type(&de, "dunning_letter")["label"], "Mahnung");
    let states: Vec<&str> = doc_type(&de, "sales_invoice")["states"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["label"].as_str().unwrap())
        .collect();
    assert!(states.contains(&"Gebucht"), "{states:?}");
    // By header, with a region and a weight.
    let (status, header) = t
        .send(
            "GET",
            "/api/meta",
            Some(&t.admin),
            None,
            &[("accept-language", "de-DE,de;q=0.9,en;q=0.8")],
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(entity(&header, "customer")["label"], "Debitor");
    // English, and a language there is no catalogue for, are English.
    for path in ["/api/meta", "/api/meta?locale=it", "/api/meta?locale=en-GB"] {
        let (_, en) = t.get(&t.admin, path).await;
        assert!(en["locale"].is_null(), "{path}");
        assert_eq!(entity(&en, "customer")["label"], "Customer", "{path}");
    }
    t.stop().await;
}

#[tokio::test]
async fn meta_answers_in_french() {
    let t = TestApp::start().await;
    let (_, fr) = t.get(&t.admin, "/api/meta?locale=fr").await;
    assert_eq!(fr["locale"], "fr");
    assert_eq!(entity(&fr, "customer")["label"], "Client");
    assert_eq!(entity(&fr, "vendor")["label"], "Fournisseur");
    assert_eq!(doc_type(&fr, "sales_invoice")["label"], "Facture client");
    assert_eq!(doc_type(&fr, "sales_delivery")["label"], "Bon de livraison");
    assert_eq!(
        doc_type(&fr, "dunning_letter")["label"],
        "Lettre de relance"
    );
    let states: Vec<&str> = doc_type(&fr, "sales_invoice")["states"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["label"].as_str().unwrap())
        .collect();
    assert!(states.contains(&"Comptabilisé"), "{states:?}");
    // Quebec French and the French of France are both this one catalogue.
    for language in ["fr-CA,fr;q=0.9,en;q=0.5", "fr-FR", "fr-BE,nl;q=0.5"] {
        let (status, header) = t
            .send(
                "GET",
                "/api/meta",
                Some(&t.admin),
                None,
                &[("accept-language", language)],
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header["locale"], "fr", "{language}");
        assert_eq!(entity(&header, "customer")["label"], "Client", "{language}");
    }
    t.stop().await;
}
