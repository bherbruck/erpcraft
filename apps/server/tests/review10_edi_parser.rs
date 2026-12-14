//! Review 10: the EDIFACT reader on hostile UNA service strings and
//! release characters. Pure: no server.

use erpcraft_edi::edifact;

fn remadv(una: &str, amount: &str) -> Vec<u8> {
    format!(
        "{una}UNB+UNOC:3+A:14+B:14+261120:1000+X1'\
UNH+1+REMADV:D:96A:UN'\
BGM+481+T1+9'\
DOC+380+INV1'\
MOA+12:{amount}'\
UNT+5+1'\
UNZ+1+X1'"
    )
    .into_bytes()
}

fn paid(bytes: &[u8]) -> Result<Option<String>, String> {
    let mut all = edifact::read(bytes).map_err(|e| e.to_string())?;
    let i = all.pop().unwrap();
    let (remit, _) = edifact::remadv::read(&i.messages[0], &i.delimiters);
    Ok(remit.items[0].paid.map(|d| d.to_string()))
}

/// A UNA whose decimal mark is also its component separator
/// (`UNA,+,? '`): 10,50 reads as 10 (and a component 50). It should be
/// refused as two service characters that are the same.
#[test]
fn a_una_whose_decimal_mark_is_the_component_separator_is_refused() {
    let text = String::from_utf8(remadv("", "10,50")).unwrap().replace(':', ",");
    let read = paid(format!("UNA,+,? '{text}").as_bytes());
    assert!(read.is_err(), "read as {read:?}");
}

/// A UNA whose decimal mark is also its release character (`UNA:+.. '`):
/// 10.50 reads as 1050, a hundred times the amount.
#[test]
fn a_una_whose_decimal_mark_is_the_release_character_is_refused() {
    let read = paid(&remadv("UNA:+.. '", "10.50"));
    assert!(read.is_err(), "read as {read:?}");
}

/// The tokenizer refuses a control character inside data, but one after
/// the release character is taken as data.
#[test]
fn a_released_control_character_is_refused() {
    let mut bytes = remadv("UNA:+.? '", "10.50");
    let at = bytes.windows(4).position(|w| w == b"INV1").unwrap();
    bytes.splice(at + 3..at + 3, [b'?', 0x01]);
    let read = edifact::read(&bytes);
    assert!(read.is_err(), "a control byte was read as data: {read:?}");
}

/// A value may be at most 4,096 bytes, but released bytes are not counted.
#[test]
fn released_bytes_count_against_the_value_limit() {
    let long = "?+".repeat(5000);
    let bytes = remadv("UNA:+.? '", "10.50");
    let text = String::from_utf8(bytes).unwrap().replace("INV1", &long);
    let read = edifact::read(text.as_bytes());
    assert!(
        read.is_err(),
        "a 5,000-byte value was read: {:?}",
        read.map(|i| i[0].messages[0].segments[2].get(2).len())
    );
}
