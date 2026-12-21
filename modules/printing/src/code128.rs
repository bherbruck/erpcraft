//! Code 128 and GS1-128 bar patterns, for labels and travelers drawn as
//! PDF. A ZPL printer draws its own barcodes from the data.
//!
//! Text is encoded in code set B, switching to code set C for runs of
//! digits long enough to save space. A GS (ASCII 29) in the data is FNC1,
//! the separator of GS1 element strings; GS1-128 starts with FNC1.

/// The bar and space widths of each symbol value, in modules.
const PATTERNS: [&str; 107] = [
    "212222", "222122", "222221", "121223", "121322", "131222", "122213", "122312", "132212",
    "221213", "221312", "231212", "112232", "122132", "122231", "113222", "123122", "123221",
    "223211", "221132", "221231", "213212", "223112", "312131", "311222", "321122", "321221",
    "312212", "322112", "322211", "212123", "212321", "232121", "111323", "131123", "131321",
    "112313", "132113", "132311", "211313", "231113", "231311", "112133", "112331", "132131",
    "113123", "113321", "133121", "313121", "211331", "231131", "213113", "213311", "213131",
    "311123", "311321", "331121", "312113", "312311", "332111", "314111", "221411", "431111",
    "111224", "111422", "121124", "121421", "141122", "141221", "112214", "112412", "122114",
    "122411", "142112", "142211", "241211", "221114", "413111", "241112", "134111", "111242",
    "121142", "121241", "114212", "124112", "124211", "411212", "421112", "421211", "212141",
    "214121", "412121", "111143", "111341", "131141", "114113", "114311", "411113", "411311",
    "113141", "114131", "311141", "411131", "211412", "211214", "211232", "2331112",
];

const START_B: u8 = 104;
const START_C: u8 = 105;
const CODE_B: u8 = 100;
const CODE_C: u8 = 99;
const FNC1: u8 = 102;

const GS: char = '\u{1d}';

/// The symbol values of `data`, start and check symbols included, stop
/// left out. `None` for a character Code 128 B cannot carry.
pub fn symbols(data: &str, gs1: bool) -> Option<Vec<u8>> {
    let chars: Vec<char> = data.chars().collect();
    let digits_at = |i: usize| chars[i..].iter().take_while(|c| c.is_ascii_digit()).count();
    let mut out = Vec::new();
    let mut in_c = digits_at(0) >= 4 || (gs1 && chars.is_empty());
    out.push(if in_c { START_C } else { START_B });
    if gs1 {
        out.push(FNC1);
    }
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == GS {
            out.push(FNC1);
            i += 1;
            continue;
        }
        let run = digits_at(i);
        if in_c {
            if run >= 2 {
                let pair = &chars[i..i + 2];
                let value = (pair[0] as u8 - b'0') * 10 + (pair[1] as u8 - b'0');
                out.push(value);
                i += 2;
                continue;
            }
            out.push(CODE_B);
            in_c = false;
        } else if run >= 6 || (run >= 4 && i + run == chars.len()) {
            // An odd digit first, in B, keeps the run even in C.
            if run % 2 == 1 {
                out.push(c as u8 - 32);
                i += 1;
            }
            out.push(CODE_C);
            in_c = true;
            continue;
        }
        let code = c as u32;
        if !(32..=126).contains(&code) {
            return None;
        }
        out.push((code - 32) as u8);
        i += 1;
    }
    let sum: u32 = out
        .iter()
        .enumerate()
        .map(|(i, v)| u32::from(*v) * (i.max(1) as u32))
        .sum();
    out.push((sum % 103) as u8);
    Some(out)
}

/// The widths of bars and spaces, alternating and starting with a bar,
/// quiet zones left out.
pub fn widths(data: &str, gs1: bool) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for value in symbols(data, gs1)? {
        out.extend(PATTERNS[usize::from(value)].bytes().map(|b| b - b'0'));
    }
    out.extend(PATTERNS[106].bytes().map(|b| b - b'0'));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_is_eleven_modules_and_stop_thirteen() {
        for (i, p) in PATTERNS.iter().enumerate() {
            let sum: u32 = p.bytes().map(|b| u32::from(b - b'0')).sum();
            assert_eq!(sum, if i == 106 { 13 } else { 11 }, "pattern {i}");
        }
    }

    #[test]
    fn known_symbols() {
        // "PJJ123C" in code set B: the common worked example.
        let s = symbols("PJJ123C", false).unwrap();
        assert_eq!(s[0], START_B);
        assert_eq!(&s[1..8], &[48, 42, 42, 17, 18, 19, 35]);
        assert_eq!(*s.last().unwrap(), 55);
        // Digits go into code set C in pairs.
        let s = symbols("123456", false).unwrap();
        assert_eq!(&s[..4], &[START_C, 12, 34, 56]);
        // GS1-128 starts with FNC1, and GS is FNC1.
        let s = symbols("0109501101530003\u{1d}10AB", true).unwrap();
        assert_eq!(&s[..3], &[START_C, FNC1, 1]);
        assert!(s.contains(&FNC1));
        assert!(symbols("é", false).is_none());
        assert_eq!(widths("A", false).unwrap().len(), 6 * 3 + 7);
    }
}
