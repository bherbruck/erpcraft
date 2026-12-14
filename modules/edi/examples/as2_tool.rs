//! AS2 messages packed and opened from the command line, for trying the
//! format layer against other implementations by hand (README.md, "AS2
//! interoperability"). Not part of the server.
//!
//! ```text
//! as2_tool make NAME DIR
//! as2_tool pack PAYLOAD OUR_CERT OUR_KEY THEIR_CERT OUT_DIR [plain|sign|encrypt|both|all]
//! as2_tool unpack HEADERS BODY OUR_CERT OUR_KEY THEIR_CERT
//! as2_tool mdn HEADERS BODY THEIR_CERT
//! ```
//!
//! HEADERS is a file of `Name: value` lines; `pack` writes `headers` and
//! `body` in OUT_DIR.

use std::fs;

use erpcraft_edi::as2::cms::{Cipher, Digest, OwnKey, certificate_from_pem};
use erpcraft_edi::as2::{cert, mdn, message};

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn headers(path: &str) -> Vec<(String, String)> {
    read(path)
        .lines()
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("make") => {
            let made = cert::make(&args[1], 365).expect("made");
            fs::create_dir_all(&args[2]).expect("dir");
            fs::write(format!("{}/cert.pem", args[2]), made.certificate_pem).expect("written");
            fs::write(format!("{}/key.pem", args[2]), made.key_pem).expect("written");
        }
        Some("pack") => {
            let payload = fs::read(&args[1]).expect("payload");
            let ours = OwnKey::from_pem(&read(&args[2]), &read(&args[3])).expect("our key");
            let theirs = certificate_from_pem(&read(&args[4])).expect("their certificate");
            let mode = args.get(6).map_or("both", String::as_str);
            let packed = message::pack(&message::Packing {
                payload: &payload,
                payload_type: "application/edi-x12",
                filename: Some("message.edi"),
                compress: mode == "all",
                sign: matches!(mode, "sign" | "both" | "all").then_some((&ours, Digest::Sha256)),
                encrypt: matches!(mode, "encrypt" | "both" | "all")
                    .then_some((&theirs, Cipher::Aes256)),
            })
            .expect("packed");
            let head: String = packed
                .outer
                .headers
                .iter()
                .map(|(n, v)| format!("{n}: {v}\n"))
                .collect();
            fs::write(format!("{}/headers", args[5]), head).expect("written");
            fs::write(format!("{}/body", args[5]), &packed.outer.body).expect("written");
            println!("MIC: {}", packed.mic.header());
        }
        Some("unpack") => {
            let h = headers(&args[1]);
            let body = fs::read(&args[2]).expect("body");
            let ours = OwnKey::from_pem(&read(&args[3]), &read(&args[4])).expect("our key");
            let theirs = certificate_from_pem(&read(&args[5])).expect("their certificate");
            let opened = message::unpack(
                &h,
                &body,
                &message::Opening {
                    keys: std::slice::from_ref(&ours),
                    partner: std::slice::from_ref(&theirs),
                    allow_legacy: false,
                    require_signed: false,
                    require_encrypted: false,
                    limit: 4 * 1024 * 1024,
                    mic_digests: &[],
                },
            )
            .unwrap_or_else(|e| panic!("not opened: {e}"));
            println!(
                "signed: {:?}, encrypted: {}, compressed: {}, MIC: {}",
                opened.signed,
                opened.encrypted,
                opened.compressed,
                opened.mic.header()
            );
            println!("{}", String::from_utf8_lossy(&opened.payload));
        }
        Some("mdn") => {
            let h = headers(&args[1]);
            let body = fs::read(&args[2]).expect("body");
            let theirs = certificate_from_pem(&read(&args[3])).expect("their certificate");
            let read = mdn::read(&h, &body, std::slice::from_ref(&theirs), false, false)
                .unwrap_or_else(|e| panic!("not read: {e}"));
            println!("{read:#?}");
        }
        _ => eprintln!("as2_tool make|pack|unpack|mdn ..."),
    }
}
