//! GS1 application identifiers: reading the element strings on GS1-128
//! barcodes, GS1 DataMatrix and GS1 QR codes, and writing them for labels.
//!
//! A GS1 element string is a run of application identifiers (AIs), each a
//! number of two to four digits that says what the value after it is: `00`
//! an SSCC, `01` a GTIN, `10` a lot, `17` an expiry date, `21` a serial
//! number, `30` a count. Some AIs have a fixed length; a variable one ends
//! with the FNC1 separator (ASCII 29, GS) unless it is last.
//!
//! A scan arrives in one of three ways, all read here:
//!
//! - as the scanner sends it, with an AIM symbology identifier (`]C1`
//!   GS1-128, `]d2` GS1 DataMatrix, `]Q3` GS1 QR, `]e0` GS1 DataBar) and GS
//!   between variable fields;
//! - without the identifier, starting with `00` or `01` and passing that
//!   element's check digit (a keyboard scanner set up plainly);
//! - as people write it, with each AI in brackets: `(01)09501101530003(10)AB12`.
//!
//! Check digits are verified; a string that fails them is not a GS1
//! string. Dates come out as ISO dates, and amounts with their decimals.

use chrono::{Datelike, NaiveDate, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The FNC1 separator as keyboard scanners send it.
pub const GS: char = '\u{1d}';

/// What one AI holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiSpec {
    /// The AI. For an AI with a decimal point position (`310n`), its
    /// first three digits.
    pub ai: &'static str,
    /// The value's length when fixed.
    pub fixed: Option<usize>,
    /// The value's longest length.
    pub max: usize,
    /// The value is digits only.
    pub numeric: bool,
    /// The fourth digit of the AI is where the decimal point goes.
    pub decimals: bool,
    /// What it is.
    pub title: &'static str,
}

const fn fixed(ai: &'static str, len: usize, title: &'static str) -> AiSpec {
    AiSpec {
        ai,
        fixed: Some(len),
        max: len,
        numeric: true,
        decimals: false,
        title,
    }
}

const fn var(ai: &'static str, max: usize, numeric: bool, title: &'static str) -> AiSpec {
    AiSpec {
        ai,
        fixed: None,
        max,
        numeric,
        decimals: false,
        title,
    }
}

const fn measure(ai: &'static str, title: &'static str) -> AiSpec {
    AiSpec {
        ai,
        fixed: Some(6),
        max: 6,
        numeric: true,
        decimals: true,
        title,
    }
}

/// The AIs read. Others make the string unreadable rather than guessed.
const SPECS: &[AiSpec] = &[
    fixed("00", 18, "SSCC"),
    fixed("01", 14, "GTIN"),
    fixed("02", 14, "GTIN of contained trade items"),
    var("10", 20, false, "Batch or lot number"),
    fixed("11", 6, "Production date"),
    fixed("12", 6, "Due date"),
    fixed("13", 6, "Packaging date"),
    fixed("15", 6, "Best before date"),
    fixed("16", 6, "Sell by date"),
    fixed("17", 6, "Expiration date"),
    fixed("20", 2, "Internal product variant"),
    var("21", 20, false, "Serial number"),
    var("22", 20, false, "Consumer product variant"),
    var("240", 30, false, "Additional product identification"),
    var("241", 30, false, "Customer part number"),
    var("250", 30, false, "Secondary serial number"),
    var("251", 30, false, "Reference to source entity"),
    var("30", 8, true, "Variable count of items"),
    measure("310", "Net weight, kilograms"),
    measure("311", "Length, metres"),
    measure("312", "Width, metres"),
    measure("313", "Depth, metres"),
    measure("314", "Area, square metres"),
    measure("315", "Net volume, litres"),
    measure("316", "Net volume, cubic metres"),
    measure("320", "Net weight, pounds"),
    measure("330", "Logistic weight, kilograms"),
    measure("340", "Logistic weight, pounds"),
    var("37", 8, true, "Count of trade items contained"),
    var("400", 30, false, "Customer's purchase order number"),
    var(
        "401",
        30,
        false,
        "Global identification number for consignment",
    ),
    fixed("402", 17, "Global shipment identification number"),
    var("403", 30, false, "Routing code"),
    fixed("410", 13, "Ship to global location number"),
    fixed("411", 13, "Bill to global location number"),
    fixed("412", 13, "Purchased from global location number"),
    fixed("413", 13, "Ship for global location number"),
    fixed("414", 13, "Identification of a physical location"),
    fixed("415", 13, "Invoicing party global location number"),
    fixed("416", 13, "Production or service location"),
    var("420", 20, false, "Ship to postal code"),
    fixed("422", 3, "Country of origin"),
    fixed("7003", 10, "Expiration date and time"),
    var("8004", 30, false, "Global individual asset identifier"),
    var("90", 30, false, "Information agreed between partners"),
    var("91", 90, false, "Company internal information"),
    var("92", 90, false, "Company internal information"),
    var("93", 90, false, "Company internal information"),
    var("94", 90, false, "Company internal information"),
    var("95", 90, false, "Company internal information"),
    var("96", 90, false, "Company internal information"),
    var("97", 90, false, "Company internal information"),
    var("98", 90, false, "Company internal information"),
    var("99", 90, false, "Company internal information"),
];

/// What the AI `ai` holds: `01`, `10`, or `3103` for a measure with three
/// decimals. `None` for an AI not read.
pub fn spec(ai: &str) -> Option<&'static AiSpec> {
    if !ai.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    SPECS.iter().find(|s| {
        if s.decimals {
            ai.len() == 4 && ai.starts_with(s.ai) && ai.as_bytes()[3] <= b'5'
        } else {
            ai == s.ai
        }
    })
}

/// One element: an AI and its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Element {
    pub ai: String,
    pub value: String,
}

/// What a GS1 string says, element by element, with the common ones
/// picked out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Gs1 {
    /// Every element, in order.
    pub elements: Vec<Element>,
    /// The SSCC (AI 00): 18 digits.
    pub sscc: Option<String>,
    /// The GTIN (AI 01, else 02): 14 digits.
    pub gtin: Option<String>,
    /// The lot (AI 10).
    pub lot: Option<String>,
    /// The serial number (AI 21).
    pub serial: Option<String>,
    /// A quantity, as an exact decimal: the count (AI 30, else 37), else
    /// the first measure (310n to 340n) with its decimals.
    pub quantity: Option<String>,
    /// The unit of `quantity` when it is a measure: kg, m, m2, l, m3, lb.
    /// None for a count.
    pub quantity_unit: Option<String>,
    /// The expiry date (AI 17), ISO.
    pub expiry: Option<String>,
    /// The best before date (AI 15), ISO.
    pub best_before: Option<String>,
    /// The production date (AI 11), ISO.
    pub production_date: Option<String>,
}

impl Gs1 {
    /// The value of the first element with the AI `ai`.
    pub fn get(&self, ai: &str) -> Option<&str> {
        self.elements
            .iter()
            .find(|e| e.ai == ai)
            .map(|e| e.value.as_str())
    }
}

/// The GS1 mod-10 check digit of `digits` (without it).
pub fn check_digit(digits: &str) -> Option<u8> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sum: u32 = digits
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, b)| u32::from(b - b'0') * if i % 2 == 0 { 3 } else { 1 })
        .sum();
    Some(((10 - sum % 10) % 10) as u8)
}

/// Whether the last digit of `digits` is their check digit.
pub fn valid_check_digit(digits: &str) -> bool {
    digits.len() >= 2
        && check_digit(&digits[..digits.len() - 1])
            .is_some_and(|c| digits.as_bytes()[digits.len() - 1] == b'0' + c)
}

/// A GTIN-8, -12, -13 or -14 with a valid check digit as 14 digits; the
/// form GTIN code rows are kept in. `None` for anything else.
pub fn gtin14(text: &str) -> Option<String> {
    let text = text.trim();
    let ok = matches!(text.len(), 8 | 12 | 13 | 14)
        && text.bytes().all(|b| b.is_ascii_digit())
        && valid_check_digit(text);
    ok.then(|| format!("{text:0>14}"))
}

/// A date written YYMMDD, with the century GS1 gives it (within 49 years
/// back and 50 ahead of `today`) and day 00 as the month's last day.
fn date(value: &str, today: NaiveDate) -> Option<NaiveDate> {
    let n = |range: std::ops::Range<usize>| value.get(range)?.parse::<u32>().ok();
    let (yy, mm, dd) = (n(0..2)?, n(2..4)?, n(4..6)?);
    let current = today.year();
    let century = current - current.rem_euclid(100);
    let diff = yy as i32 - current.rem_euclid(100);
    let year = century
        + yy as i32
        + match diff {
            51..=99 => -100,
            -99..=-50 => 100,
            _ => 0,
        };
    if dd == 0 {
        let first = NaiveDate::from_ymd_opt(year, mm, 1)?;
        let next = first.checked_add_months(chrono::Months::new(1))?;
        return next.pred_opt();
    }
    NaiveDate::from_ymd_opt(year, mm, dd)
}

fn unit(ai: &str) -> Option<&'static str> {
    Some(match ai.get(..3)? {
        "310" | "330" => "kg",
        "311" | "312" | "313" => "m",
        "314" => "m2",
        "315" => "l",
        "316" => "m3",
        "320" | "340" => "lb",
        _ => return None,
    })
}

/// `digits` with a decimal point `places` from the right, as an exact
/// decimal without needless zeros.
fn with_decimals(digits: &str, places: usize) -> String {
    let digits = format!("{digits:0>width$}", width = places + 1);
    let (int, frac) = digits.split_at(digits.len() - places);
    let int = int.trim_start_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    let frac = frac.trim_end_matches('0');
    if frac.is_empty() {
        int.to_owned()
    } else {
        format!("{int}.{frac}")
    }
}

/// Why a string is not a GS1 string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable(pub String);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The AIM symbology identifiers that announce GS1 data.
const AIM_GS1: &[&str] = &["]C1", "]d2", "]Q3", "]e0", "]J1"];

/// Read `raw` as a GS1 element string, if it is one. `Ok(None)`: it does
/// not look like one (plain text). `Err`: it says it is one (an AIM
/// identifier, brackets, a separator) but cannot be read.
pub fn parse(raw: &str) -> Result<Option<Gs1>, Unreadable> {
    parse_on(raw, Utc::now().date_naive())
}

/// [`parse`], with today's date given (for the century of two-digit years).
pub fn parse_on(raw: &str, today: NaiveDate) -> Result<Option<Gs1>, Unreadable> {
    let text = raw.trim_matches(|c: char| c.is_whitespace() && c != GS);
    let (announced, body) = match AIM_GS1.iter().find(|p| text.starts_with(**p)) {
        Some(prefix) => (true, &text[prefix.len()..]),
        None => (false, text),
    };
    let elements = if body.starts_with('(') {
        bracketed(body)?
    } else if announced || body.contains(GS) {
        run(body.trim_start_matches(GS))?
    } else {
        // Plain digits: GS1 only when it starts as an SSCC or a GTIN does
        // and the whole of it reads.
        let looks = (body.starts_with("00") && body.len() >= 20)
            || (body.starts_with("01") && body.len() >= 16);
        if !looks || !body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Ok(None);
        }
        match run(body) {
            Ok(elements) => elements,
            Err(_) => return Ok(None),
        }
    };
    if elements.is_empty() {
        return Err(Unreadable("it holds no element".into()));
    }
    let mut out = Gs1 {
        elements: elements.clone(),
        ..Gs1::default()
    };
    for Element { ai, value } in &elements {
        let spec = spec(ai).expect("checked when read");
        if matches!(
            ai.as_str(),
            "00" | "01" | "02" | "410" | "411" | "412" | "413" | "414" | "415" | "416"
        ) && !valid_check_digit(value)
        {
            return Err(Unreadable(format!(
                "the {} ({ai}) {value} fails its check digit",
                spec.title
            )));
        }
        let iso = |label: &str| {
            date(value, today)
                .map(|d| d.to_string())
                .ok_or_else(|| Unreadable(format!("the {label} ({ai}) {value} is not a date")))
        };
        match ai.as_str() {
            "00" => out.sscc = Some(value.clone()),
            "01" => out.gtin = Some(value.clone()),
            "02" if out.gtin.is_none() => out.gtin = Some(value.clone()),
            "10" => out.lot = Some(value.clone()),
            "21" => out.serial = Some(value.clone()),
            "11" => out.production_date = Some(iso("production date")?),
            "15" => out.best_before = Some(iso("best before date")?),
            "17" => out.expiry = Some(iso("expiration date")?),
            "12" | "13" | "16" => {
                iso(spec.title)?;
            }
            "30" | "37" if out.quantity.is_none() || out.quantity_unit.is_some() => {
                out.quantity = Some(with_decimals(value, 0));
                out.quantity_unit = None;
            }
            _ if spec.decimals && out.quantity.is_none() => {
                let places = usize::from(ai.as_bytes()[3] - b'0');
                out.quantity = Some(with_decimals(value, places));
                out.quantity_unit = unit(ai).map(str::to_owned);
            }
            _ => {}
        }
    }
    Ok(Some(out))
}

/// The AI at the start of `text` and its spec.
fn ai_at(text: &str) -> Option<(&str, &'static AiSpec)> {
    (2..=4).find_map(|len| {
        let ai = text.get(..len)?;
        spec(ai).map(|s| (ai, s))
    })
}

fn checked(ai: &str, spec: &AiSpec, value: &str) -> Result<(), Unreadable> {
    let len = value.chars().count();
    let wrong_len = match spec.fixed {
        Some(n) => len != n,
        None => len == 0 || len > spec.max,
    };
    if wrong_len {
        return Err(Unreadable(format!(
            "the {} ({ai}) has {len} characters",
            spec.title
        )));
    }
    if spec.numeric && !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Unreadable(format!(
            "the {} ({ai}) must be digits",
            spec.title
        )));
    }
    // GS1 character set 82: printable ASCII.
    if !value.chars().all(|c| c.is_ascii_graphic()) {
        return Err(Unreadable(format!(
            "the {} ({ai}) holds characters GS1 does not allow",
            spec.title
        )));
    }
    Ok(())
}

/// Elements written as scanners send them: AIs and values run together,
/// a variable value ended by GS.
fn run(mut text: &str) -> Result<Vec<Element>, Unreadable> {
    let mut out = Vec::new();
    while !text.is_empty() {
        let (ai, spec) =
            ai_at(text).ok_or_else(|| Unreadable(format!("no known AI starts '{text}'")))?;
        let rest = &text[ai.len()..];
        let (value, next) = match spec.fixed {
            Some(n) => {
                let end = rest.char_indices().nth(n).map_or(rest.len(), |(i, _)| i);
                (&rest[..end], &rest[end..])
            }
            None => match rest.find(GS) {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            },
        };
        checked(ai, spec, value)?;
        out.push(Element {
            ai: ai.to_owned(),
            value: value.to_owned(),
        });
        text = next.trim_start_matches(GS);
    }
    Ok(out)
}

/// Elements written for people: `(01)09501101530003(10)AB12`.
fn bracketed(mut text: &str) -> Result<Vec<Element>, Unreadable> {
    let mut out = Vec::new();
    while !text.is_empty() {
        let inner = text
            .strip_prefix('(')
            .ok_or_else(|| Unreadable(format!("expected '(' at '{text}'")))?;
        let close = inner
            .find(')')
            .ok_or_else(|| Unreadable("an AI is not closed with ')'".into()))?;
        let ai = &inner[..close];
        let spec = spec(ai).ok_or_else(|| Unreadable(format!("the AI {ai} is not known")))?;
        let rest = &inner[close + 1..];
        let end = rest.find('(').unwrap_or(rest.len());
        let value = rest[..end].trim_end_matches(GS);
        checked(ai, spec, value)?;
        out.push(Element {
            ai: ai.to_owned(),
            value: value.to_owned(),
        });
        text = &rest[end..];
    }
    Ok(out)
}

/// The two ways a label writes elements: for people, with the AIs in
/// brackets, and for the barcode, AIs and values run together with GS
/// after every variable value that is not last. Each value is checked.
pub fn encode(elements: &[Element]) -> Result<(String, String), Unreadable> {
    let mut human = String::new();
    let mut data = String::new();
    for (i, Element { ai, value }) in elements.iter().enumerate() {
        let spec = spec(ai).ok_or_else(|| Unreadable(format!("the AI {ai} is not known")))?;
        checked(ai, spec, value)?;
        human.push_str(&format!("({ai}){value}"));
        data.push_str(ai);
        data.push_str(value);
        if spec.fixed.is_none() && i + 1 < elements.len() {
            data.push(GS);
        }
    }
    Ok((human, data))
}

/// The SSCC for a company prefix, an extension digit and a serial
/// reference: 18 digits with the check digit.
pub fn sscc(extension: u8, company_prefix: &str, serial: u64) -> Option<String> {
    let width = 16usize.checked_sub(company_prefix.len())?;
    let serial = format!("{serial:0>width$}");
    if serial.len() != width || extension > 9 {
        return None;
    }
    let body = format!("{extension}{company_prefix}{serial}");
    Some(format!("{body}{}", check_digit(&body)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
    }

    #[test]
    fn check_digits() {
        assert_eq!(check_digit("0950110153000"), Some(3));
        assert!(valid_check_digit("09501101530003"));
        assert!(!valid_check_digit("09501101530004"));
        assert_eq!(gtin14("9501101530003").as_deref(), Some("09501101530003"));
        assert_eq!(gtin14("9501101530004"), None);
        assert_eq!(gtin14("ABC"), None);
        let s = sscc(0, "0614141", 123456789).unwrap();
        assert_eq!(s.len(), 18);
        assert!(valid_check_digit(&s));
    }

    #[test]
    fn a_gs1_128_scan_with_separators() {
        let raw = "]C1010950110153000317270101\u{1d}10AB-123\u{1d}3103001250";
        let g = parse_on(raw, today()).unwrap().unwrap();
        assert_eq!(g.gtin.as_deref(), Some("09501101530003"));
        assert_eq!(g.expiry.as_deref(), Some("2027-01-01"));
        assert_eq!(g.lot.as_deref(), Some("AB-123"));
        assert_eq!(g.quantity.as_deref(), Some("1.25"));
        assert_eq!(g.quantity_unit.as_deref(), Some("kg"));
    }

    #[test]
    fn brackets_and_plain_sscc() {
        let g = parse_on("(01)09501101530003(10)L1(30)12", today())
            .unwrap()
            .unwrap();
        assert_eq!(g.lot.as_deref(), Some("L1"));
        assert_eq!(g.quantity.as_deref(), Some("12"));
        assert_eq!(g.quantity_unit, None);
        let s = sscc(1, "0614141", 42).unwrap();
        let g = parse_on(&format!("00{s}"), today()).unwrap().unwrap();
        assert_eq!(g.sscc.as_deref(), Some(s.as_str()));
    }

    #[test]
    fn plain_text_is_not_gs1_and_a_bad_check_digit_is_refused() {
        assert_eq!(parse_on("BIN-A-01", today()).unwrap(), None);
        assert_eq!(parse_on("0012", today()).unwrap(), None);
        assert!(parse_on("(01)09501101530004", today()).is_err());
        assert!(parse_on("]C1ABC", today()).is_err());
    }

    #[test]
    fn dates_take_their_century_and_day_zero() {
        assert_eq!(
            date("270200", today()),
            NaiveDate::from_ymd_opt(2027, 2, 28)
        );
        assert_eq!(
            date("991231", today()),
            NaiveDate::from_ymd_opt(1999, 12, 31)
        );
        assert_eq!(
            date("761231", today()),
            NaiveDate::from_ymd_opt(2076, 12, 31)
        );
        assert_eq!(
            date("771231", today()),
            NaiveDate::from_ymd_opt(1977, 12, 31)
        );
    }

    #[test]
    fn encode_puts_separators_after_variable_values_only() {
        let els = [
            Element {
                ai: "01".into(),
                value: "09501101530003".into(),
            },
            Element {
                ai: "10".into(),
                value: "L1".into(),
            },
            Element {
                ai: "17".into(),
                value: "270101".into(),
            },
        ];
        let (human, data) = encode(&els).unwrap();
        assert_eq!(human, "(01)09501101530003(10)L1(17)270101");
        assert_eq!(data, "010950110153000310L1\u{1d}17270101");
        let back = parse_on(&format!("]C1{data}"), today()).unwrap().unwrap();
        assert_eq!(back.elements, els);
    }
}
