//! A bounded MIME reader and writer, for what AS2 carries: one entity
//! (headers, a blank line, a body), or a multipart body split at its
//! boundary. A signature covers the exact bytes of a part, so the reader
//! hands back byte ranges of what it was given and never rewrites them.

use base64::Engine;

use super::{As2Error, Failure};

/// The most header lines an entity may have, after unfolding.
const MAX_HEADERS: usize = 100;
/// The most bytes of an entity's headers.
const MAX_HEADER_BYTES: usize = 64 * 1024;
/// The most parts of a multipart body.
const MAX_PARTS: usize = 16;

/// One MIME entity, borrowed from the bytes it was read from.
#[derive(Debug, Clone)]
pub struct Entity<'a> {
    /// Headers and body exactly as they were given: what a signature over
    /// this entity covers.
    pub raw: &'a [u8],
    /// The headers, unfolded, in their order.
    pub headers: Vec<(String, String)>,
    /// The body, still in its transfer encoding.
    pub body: &'a [u8],
}

impl<'a> Entity<'a> {
    /// Read an entity: headers up to the first empty line, then the body.
    pub fn parse(raw: &'a [u8]) -> Result<Entity<'a>, As2Error> {
        let (head_end, body_start) = header_end(raw).ok_or_else(|| {
            As2Error::new(
                Failure::Unexpected,
                "a MIME entity has no end of its headers",
            )
        })?;
        if head_end > MAX_HEADER_BYTES {
            return Err(As2Error::new(
                Failure::Unexpected,
                "a MIME entity's headers are longer than 64 KiB",
            ));
        }
        let headers = parse_headers(&raw[..head_end])?;
        Ok(Entity {
            raw,
            headers,
            body: &raw[body_start..],
        })
    }

    /// An entity whose headers came from elsewhere (an HTTP request's),
    /// with `body` as its body. Its `raw` is the body alone.
    pub fn with_headers(headers: Vec<(String, String)>, body: &'a [u8]) -> Entity<'a> {
        Entity {
            raw: body,
            headers,
            body,
        }
    }

    /// The first header of this name, compared without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }

    /// The media type, lower case, without parameters: `text/plain` when
    /// none is given.
    pub fn media_type(&self) -> String {
        self.header("content-type")
            .map(media_type)
            .unwrap_or_else(|| "text/plain".into())
    }

    /// A parameter of the Content-Type, such as `boundary` or
    /// `smime-type`.
    pub fn content_type_param(&self, name: &str) -> Option<String> {
        self.header("content-type").and_then(|v| param(v, name))
    }

    /// The body with its transfer encoding undone.
    pub fn decoded_body(&self) -> Result<Vec<u8>, As2Error> {
        decode(
            self.header("content-transfer-encoding").unwrap_or("binary"),
            self.body,
        )
    }

    /// The parts of a multipart body, each an entity.
    pub fn parts(&self) -> Result<Vec<Entity<'a>>, As2Error> {
        let boundary = self.content_type_param("boundary").ok_or_else(|| {
            As2Error::new(Failure::Unexpected, "a multipart entity names no boundary")
        })?;
        split(self.body, &boundary)?
            .into_iter()
            .map(Entity::parse)
            .collect()
    }
}

/// The first header of this name in `headers`, compared without case.
pub fn header<'h>(headers: &'h [(String, String)], name: &str) -> Option<&'h str> {
    headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Where the headers end, and where the body starts: after the first
/// CRLF CRLF, or LF LF.
fn header_end(raw: &[u8]) -> Option<(usize, usize)> {
    // An entity with no headers at all starts with its blank line.
    if raw.starts_with(b"\r\n") {
        return Some((0, 2));
    }
    if raw.starts_with(b"\n") {
        return Some((0, 1));
    }
    let limit = raw.len().min(MAX_HEADER_BYTES + 4);
    let mut i = 0;
    while i < limit {
        if raw[i] == b'\n' {
            if raw.get(i + 1) == Some(&b'\n') {
                return Some((i + 1, i + 2));
            }
            if raw.get(i + 1) == Some(&b'\r') && raw.get(i + 2) == Some(&b'\n') {
                return Some((i + 1, i + 3));
            }
        }
        i += 1;
    }
    None
}

fn parse_headers(block: &[u8]) -> Result<Vec<(String, String)>, As2Error> {
    let text = String::from_utf8_lossy(block);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            // A continuation of the header before.
            match headers.last_mut() {
                Some((_, value)) => {
                    value.push(' ');
                    value.push_str(line.trim());
                }
                None => {
                    return Err(As2Error::new(
                        Failure::Unexpected,
                        "a MIME entity starts with a folded line",
                    ));
                }
            }
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(As2Error::new(
                Failure::Unexpected,
                "a MIME header line has no colon",
            ));
        };
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
        if headers.len() > MAX_HEADERS {
            return Err(As2Error::new(
                Failure::Unexpected,
                "a MIME entity has more than 100 headers",
            ));
        }
    }
    Ok(headers)
}

/// The media type of a Content-Type value, lower case.
pub fn media_type(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// A parameter of a header value such as `multipart/signed;
/// boundary="x"; micalg=sha-256`, unquoted.
pub fn param(value: &str, name: &str) -> Option<String> {
    let mut rest = value.split_once(';')?.1;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.is_empty() {
            return None;
        }
        let (key, after) = trimmed.split_once('=')?;
        let after = after.trim_start();
        let (found, next) = if let Some(quoted) = after.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = quoted.char_indices();
            let mut end = quoted.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    '\\' => {
                        if let Some((_, escaped)) = chars.next() {
                            out.push(escaped);
                        }
                    }
                    '"' => {
                        end = i + 1;
                        break;
                    }
                    c => out.push(c),
                }
            }
            let next = quoted[end..].split_once(';').map_or("", |(_, n)| n);
            (out, next)
        } else {
            match after.split_once(';') {
                Some((v, n)) => (v.trim().to_owned(), n),
                None => (after.trim().to_owned(), ""),
            }
        };
        if key.trim().eq_ignore_ascii_case(name) {
            return Some(found);
        }
        rest = next;
    }
}

/// The parts of a multipart body: the bytes between its delimiters,
/// without the line break that belongs to the delimiter after each.
pub fn split<'a>(body: &'a [u8], boundary: &str) -> Result<Vec<&'a [u8]>, As2Error> {
    if boundary.is_empty() || boundary.len() > 200 {
        return Err(As2Error::new(
            Failure::Unexpected,
            "a multipart boundary is empty or longer than 200 characters",
        ));
    }
    let delimiter = format!("--{boundary}");
    let delimiter = delimiter.as_bytes();
    // Every line that starts with the delimiter, at the start of the body
    // or after a line break.
    let mut marks: Vec<(usize, usize, bool)> = Vec::new(); // (line start, after line, closing)
    let mut i = 0;
    while i + delimiter.len() <= body.len() {
        let at_line = i == 0 || body[i - 1] == b'\n';
        if at_line && body[i..].starts_with(delimiter) {
            let rest = &body[i + delimiter.len()..];
            let closing = rest.starts_with(b"--");
            // The rest of the delimiter line (transport padding) is skipped.
            let end = rest
                .iter()
                .position(|&b| b == b'\n')
                .map_or(body.len(), |p| i + delimiter.len() + p + 1);
            marks.push((i, end, closing));
            if closing {
                break;
            }
            i = end;
            continue;
        }
        i += 1;
    }
    if !marks.last().is_some_and(|m| m.2) {
        return Err(As2Error::new(
            Failure::Unexpected,
            "a multipart body has no closing delimiter",
        ));
    }
    let mut parts = Vec::new();
    for pair in marks.windows(2) {
        let start = pair[0].1;
        let mut end = pair[1].0;
        // The line break before a delimiter belongs to the delimiter.
        if end > start && body[end - 1] == b'\n' {
            end -= 1;
            if end > start && body[end - 1] == b'\r' {
                end -= 1;
            }
        }
        parts.push(&body[start..end.max(start)]);
        if parts.len() > MAX_PARTS {
            return Err(As2Error::new(
                Failure::Unexpected,
                "a multipart body has more than 16 parts",
            ));
        }
    }
    Ok(parts)
}

/// A body with its transfer encoding undone.
pub fn decode(encoding: &str, body: &[u8]) -> Result<Vec<u8>, As2Error> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => {
            let clean: Vec<u8> = body
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            base64::engine::general_purpose::STANDARD
                .decode(&clean)
                .map_err(|_| As2Error::new(Failure::Unexpected, "a base64 body does not decode"))
        }
        "quoted-printable" => Ok(quoted_printable(body)),
        "" | "binary" | "7bit" | "8bit" => Ok(body.to_vec()),
        other => Err(As2Error::new(
            Failure::Unexpected,
            format!("the transfer encoding {other} is not known"),
        )),
    }
}

fn quoted_printable(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < body.len() {
        if body[i] == b'=' {
            if body.get(i + 1) == Some(&b'\r') && body.get(i + 2) == Some(&b'\n') {
                i += 3;
                continue;
            }
            if body.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if let (Some(h), Some(l)) = (
                body.get(i + 1).copied().and_then(hex),
                body.get(i + 2).copied().and_then(hex),
            ) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(body[i]);
        i += 1;
    }
    out
}

/// An entity as bytes: each header on its own line, a blank line, the
/// body. Lines end in CRLF.
pub fn write(headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 256);
    for (name, value) in headers {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

/// A multipart body of these parts, each already an entity.
pub fn write_multipart(boundary: &str, parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(b"--");
        out.extend_from_slice(boundary.as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(part);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    out
}

/// Bytes as base64 in lines of 76 characters, each ending in CRLF.
pub fn base64_lines(bytes: &[u8]) -> Vec<u8> {
    let text = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut out = Vec::with_capacity(text.len() + text.len() / 76 * 2 + 2);
    for chunk in text.as_bytes().chunks(76) {
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// A boundary nobody's data contains: random.
pub fn boundary() -> String {
    let mut bytes = [0u8; 18];
    aws_lc_rs::rand::fill(&mut bytes).ok();
    format!(
        "----=_erpcraft_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entity_and_its_parts_are_read_as_ranges() {
        let raw = b"Content-Type: multipart/signed; protocol=\"application/pkcs7-signature\";\r\n\
            \tmicalg=sha-256; boundary=\"b1\"\r\n\r\n\
            --b1\r\nContent-Type: application/edi-x12\r\n\r\nISA*00~\r\n\
            --b1\r\nContent-Type: application/pkcs7-signature\r\n\
            Content-Transfer-Encoding: base64\r\n\r\nAQID\r\n--b1--\r\n";
        let entity = Entity::parse(raw).unwrap();
        assert_eq!(entity.media_type(), "multipart/signed");
        assert_eq!(
            entity.content_type_param("micalg").as_deref(),
            Some("sha-256")
        );
        assert_eq!(
            entity.content_type_param("protocol").as_deref(),
            Some("application/pkcs7-signature")
        );
        let parts = entity.parts().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0].raw,
            &b"Content-Type: application/edi-x12\r\n\r\nISA*00~"[..]
        );
        assert_eq!(parts[0].body, b"ISA*00~");
        assert_eq!(parts[1].decoded_body().unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn what_is_not_mime_is_refused_and_returns() {
        assert!(Entity::parse(b"no blank line").is_err());
        assert!(split(b"--b\r\nX: y\r\n\r\nz\r\n", "b").is_err());
        let many = format!("{}--b--\r\n", "--b\r\n\r\nx\r\n".repeat(20));
        assert!(split(many.as_bytes(), "b").is_err());
        for cut in 0..60 {
            let raw = b"Content-Type: multipart/x; boundary=b\r\n\r\n--b\r\n\r\nx\r\n--b--\r\n";
            if let Ok(e) = Entity::parse(&raw[..cut.min(raw.len())]) {
                let _ = e.parts();
            }
        }
    }

    #[test]
    fn parameters_and_encodings() {
        assert_eq!(param("a/b; x=\"q\\\"r\"; y=2", "y").as_deref(), Some("2"));
        assert_eq!(param("a/b; x=\"q\\\"r\"", "x").as_deref(), Some("q\"r"));
        assert_eq!(quoted_printable(b"a=3Db=\r\nc"), b"a=bc");
        let written = write(&[("Content-Type", "text/plain".into())], b"hi");
        let read = Entity::parse(&written).unwrap();
        assert_eq!(read.body, b"hi");
        let multi = write_multipart("zz", &[&written, &written]);
        assert_eq!(
            split(&multi, "zz").unwrap(),
            vec![&written[..], &written[..]]
        );
    }
}
