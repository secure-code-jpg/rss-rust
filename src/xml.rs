#![forbid(unsafe_code)]

use std::borrow::Cow;

use anyhow::{Context, Result, ensure};
use encoding_rs::{Encoding, UTF_8};
use quick_xml::{Reader, XmlVersion, events::Event};

pub const MAX_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_ATTRIBUTES: usize = 128;
const XML_11: &str = "<?xml version=\"1.1\"?>";
const XML_10: &str = "<?xml version=\"1.0\"?>";

struct Declaration<'a> {
    body: &'a [u8],
    encoding: Option<&'static Encoding>,
    generic_utf16: bool,
    version: XmlVersion,
}

fn declaration(bytes: &[u8]) -> Result<Declaration<'_>> {
    let mut reader = Reader::from_reader(bytes);
    let mut result = Declaration {
        body: bytes,
        encoding: None,
        generic_utf16: false,
        version: XmlVersion::Implicit1_0,
    };
    if bytes.starts_with(b"<?xml")
        && let Event::Decl(decl) = reader.read_event()?
    {
        result.version = decl.xml_version()?;
        if let Some(label) = decl.encoding() {
            let label = label?;
            result.generic_utf16 = label.eq_ignore_ascii_case("utf-16");
            result.encoding =
                Some(Encoding::for_label(label.as_bytes()).context("Unsupported XML encoding")?);
        }
        result.body = &bytes[reader.buffer_position() as usize..];
    }
    Ok(result)
}

pub fn utf8(bytes: &[u8]) -> Result<Cow<'_, str>> {
    ensure!(bytes.len() <= MAX_BYTES, "XML document is too large");
    let (bom, offset) = Encoding::for_bom(bytes).map_or((None, 0), |(enc, size)| (Some(enc), size));
    let bytes = &bytes[offset..];

    if let Some(bom) = bom.filter(|bom| *bom != UTF_8) {
        let decoded = bom
            .decode_without_bom_handling_and_without_replacement(bytes)
            .context("Invalid UTF-16 XML")?;
        let decl = declaration(decoded.as_bytes())?;
        ensure!(
            decl.encoding.is_none_or(|enc| enc == bom) || decl.generic_utf16,
            "XML declaration conflicts with the byte order mark"
        );
        let body = std::str::from_utf8(decl.body)?;
        return Ok(Cow::Owned(
            with_version(Cow::Borrowed(body), decl.version)?.into_owned(),
        ));
    }

    let decl = declaration(bytes)?;
    let encoding = decl.encoding.unwrap_or(UTF_8);
    ensure!(
        bom.is_none() || encoding == UTF_8,
        "XML declaration conflicts with the byte order mark"
    );
    ensure!(
        encoding.is_ascii_compatible(),
        "XML encoding requires a byte order mark"
    );
    let text = encoding
        .decode_without_bom_handling_and_without_replacement(decl.body)
        .context("Invalid XML text encoding")?;
    with_version(text, decl.version)
}

fn with_version(text: Cow<'_, str>, version: XmlVersion) -> Result<Cow<'_, str>> {
    let prolog = match version {
        XmlVersion::Explicit1_0 => XML_10,
        XmlVersion::Explicit1_1 => XML_11,
        XmlVersion::Implicit1_0 => "",
    };
    ensure!(
        text.len() + prolog.len() <= MAX_BYTES,
        "Decoded XML document is too large"
    );
    if prolog.is_empty() {
        Ok(text)
    } else {
        Ok(Cow::Owned(format!("{prolog}{text}")))
    }
}

pub fn check_declaration(event: &Event<'_>, position: u64) -> Result<()> {
    if let Event::Decl(decl) = event {
        ensure!(
            position == XML_10.len() as u64
                && matches!(decl.as_ref(), "xml version=\"1.0\"" | "xml version=\"1.1\""),
            "Unexpected XML declaration"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_legacy_xml_to_utf8() -> Result<()> {
        let latin1 = b"<?xml version='1.0' encoding='ISO-8859-1'?><rss>caf\xe9</rss>";
        let expected = "<?xml version=\"1.0\"?><rss>café</rss>";
        assert_eq!(utf8(latin1)?, expected);

        let mut utf16 = vec![0xfe, 0xff];
        let original = "<?xml version='1.0' encoding='UTF-16'?><rss>café</rss>";
        utf16.extend(original.encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(utf8(&utf16)?, expected);
        Ok(())
    }
}
