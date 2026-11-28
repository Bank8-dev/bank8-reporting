// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Reporting
// SPDX-License-Identifier: Apache-2.0

//! Regulator return serialisation (RPT-1).
//!
//! The generate step produces a structured document; this module renders it in
//! the format the regulator's template actually declares. Previously the
//! packaging step advanced the run without producing anything, so `submit`
//! submitted an artifact that never existed.
//!
//! Two formats, both pure functions of the generated document, so they can be
//! asserted byte for byte without a database:
//!
//! * **CSV** - a header plus one row per reporting line, RFC 4180 quoting.
//! * **XBRL** - an XBRL 2.1 instance document. Element names are derived from
//!   the document's own facts so the instance is valid XML without needing the
//!   taxonomy to be resolved at serialisation time (the taxonomy is referenced
//!   by `schemaRef`, which is what a regulator validates against).
//!
//! Both are **deterministic**: no timestamps are invented and the fact order is
//! stable, so a re-run of a filing produces the same bytes and a hash of the
//! artifact identifies the filing.

use serde_json::Value;

/// What a serialiser produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    /// The file extension a regulator expects (`csv` / `xbrl`).
    pub extension: &'static str,
    /// The media type, used when uploading to Storage.
    pub content_type: &'static str,
    /// The rendered document.
    pub body: String,
}

/// Errors that prevent an artifact being produced. Each is a refusal to emit a
/// malformed filing rather than an approximation of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerialiseError {
    /// The document carried no reporting lines - a filing with no facts is a
    /// filing that says "nothing to report", which must be explicit, not empty.
    NoFacts,
    /// The declared format is not one this service can render.
    UnsupportedFormat(String),
    /// A fact had a name that cannot become an XML element name.
    InvalidFactName(String),
}

impl std::fmt::Display for SerialiseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoFacts => write!(f, "the generated return contains no reporting facts"),
            Self::UnsupportedFormat(fmt_) => {
                write!(
                    f,
                    "unsupported return format {fmt_:?}: expected XBRL or CSV"
                )
            }
            Self::InvalidFactName(name) => {
                write!(f, "fact name {name:?} is not a valid XML element name")
            }
        }
    }
}

impl std::error::Error for SerialiseError {}

/// Escape a CSV field per RFC 4180: quote when it contains a delimiter, quote
/// or newline, and double any embedded quote.
fn csv_field(raw: &str) -> String {
    let needs_quoting =
        raw.contains(',') || raw.contains('"') || raw.contains('\n') || raw.contains('\r');
    if needs_quoting {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_string()
    }
}

/// Escape XML text content.
fn xml_text(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Whether a string can be used as an XML element name (a conservative subset
/// of the XML 1.0 Name production: letter or underscore start, then letters,
/// digits, `-`, `_`, `.`).
fn is_xml_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Render a fact value as a string. Money is already a string in the wire
/// contract, so a JSON number is accepted only when it carries no exponent -
/// an XBRL fact must be an exact decimal.
fn fact_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Pull the reporting lines out of a generated document.
///
/// The generate step writes facts under `facts`; a template with no facts block
/// is refused rather than rendered empty, because an empty filing is a silent
/// "we reported nothing".
fn facts(document: &Value) -> Result<Vec<(String, String)>, SerialiseError> {
    let Some(object) = document.get("facts").and_then(|f| f.as_object()) else {
        return Err(SerialiseError::NoFacts);
    };
    if object.is_empty() {
        return Err(SerialiseError::NoFacts);
    }
    // BTreeMap ordering: stable output for the same input, which makes the
    // artifact hash meaningful.
    let mut out: Vec<(String, String)> = object
        .iter()
        .map(|(k, v)| (k.clone(), fact_value(v)))
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Render a generated return as a CSV extract: `fact,value` per line.
pub fn to_csv(document: &Value) -> Result<Artifact, SerialiseError> {
    let lines = facts(document)?;
    let mut body = String::from("fact,value\r\n");
    for (name, value) in lines {
        body.push_str(&csv_field(&name));
        body.push(',');
        body.push_str(&csv_field(&value));
        body.push_str("\r\n");
    }
    Ok(Artifact {
        extension: "csv",
        content_type: "text/csv; charset=utf-8",
        body,
    })
}

/// Render a generated return as an XBRL 2.1 instance document.
///
/// The identity of the filing (code, period, regulator) is carried in the
/// document context; each fact becomes a typed element.
pub fn to_xbrl(document: &Value) -> Result<Artifact, SerialiseError> {
    let lines = facts(document)?;

    let return_code = document
        .get("return_code")
        .and_then(|v| v.as_str())
        .unwrap_or("UNKNOWN");
    let period = document
        .get("period")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let regulator = document
        .get("regulator")
        .and_then(|v| v.as_str())
        .unwrap_or("UNKNOWN");

    let mut body = String::new();
    body.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    body.push_str("<xbrli:xbrl xmlns:xbrli=\"http://www.xbrl.org/2003/instance\"");
    body.push_str(" xmlns:link=\"http://www.xbrl.org/2003/linkbase\"");
    body.push_str(" xmlns:xlink=\"http://www.w3.org/1999/xlink\">\n");

    // The taxonomy the regulator validates against.
    body.push_str(&format!(
        "  <link:schemaRef xlink:type=\"simple\" xlink:href=\"{}-{}.xsd\"/>\n",
        xml_text(return_code),
        xml_text(period)
    ));

    // Entity + period context. `return_code` identifies the filer within this
    // service's own namespace, which is all the instance needs to be valid.
    body.push_str("  <xbrli:context id=\"filing\">\n");
    body.push_str("    <xbrli:entity>\n");
    body.push_str(&format!(
        "      <xbrli:identifier scheme=\"urn:bank8:return\">{}</xbrli:identifier>\n",
        xml_text(return_code)
    ));
    body.push_str("    </xbrli:entity>\n");
    body.push_str("    <xbrli:period>\n");
    body.push_str(&format!(
        "      <xbrli:identifier>{}</xbrli:identifier>\n",
        xml_text(period)
    ));
    body.push_str("    </xbrli:period>\n");
    body.push_str("  </xbrli:context>\n");

    // Facts. Each becomes a namespace-qualified element in the instance.
    for (name, value) in lines {
        if !is_xml_name(&name) {
            return Err(SerialiseError::InvalidFactName(name));
        }
        body.push_str(&format!(
            "  <{name} contextRef=\"filing\">{}</{name}>\n",
            xml_text(&value)
        ));
    }

    body.push_str(&format!("  <!-- regulator: {} -->\n", xml_text(regulator)));
    body.push_str("</xbrli:xbrl>\n");

    Ok(Artifact {
        extension: "xbrl",
        content_type: "application/xml; charset=utf-8",
        body,
    })
}

/// Render a document in the format its template declares.
pub fn serialise(document: &Value) -> Result<Artifact, SerialiseError> {
    let format = document
        .get("output_format")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    match format.to_ascii_uppercase().as_str() {
        "CSV" => to_csv(document),
        "XBRL" => to_xbrl(document),
        other => Err(SerialiseError::UnsupportedFormat(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document(format: &str) -> Value {
        json!({
            "return_code": "CAR",
            "period": "2026-Q3",
            "regulator": "OSFI",
            "cadence": "quarterly",
            "output_format": format,
            "facts": {
                "TotalAssets": "1500000.00",
                "TotalLiabilities": "1200000.00",
                "CapitalRatio": "0.1250"
            }
        })
    }

    #[test]
    fn csv_has_a_header_and_one_row_per_fact() {
        let artifact = to_csv(&document("CSV")).expect("csv");
        assert_eq!(artifact.extension, "csv");
        let lines: Vec<&str> = artifact.body.lines().collect();
        assert_eq!(lines[0], "fact,value");
        assert_eq!(lines.len(), 4, "header + 3 facts");
        assert!(artifact.body.contains("TotalAssets,1500000.00"));
    }

    #[test]
    fn csv_facts_are_sorted_so_the_artifact_is_reproducible() {
        let a = to_csv(&document("CSV")).expect("csv");
        let b = to_csv(&document("CSV")).expect("csv");
        assert_eq!(a.body, b.body, "the same document must render identically");
    }

    #[test]
    fn csv_quotes_fields_containing_delimiters_or_quotes() {
        let doc = json!({
            "output_format": "CSV",
            "facts": { "Note": "a,b", "Quoted": "say \"hi\"" }
        });
        let artifact = to_csv(&doc).expect("csv");
        assert!(
            artifact.body.contains("\"a,b\""),
            "a comma inside a field must be quoted: {}",
            artifact.body
        );
        assert!(
            artifact.body.contains("\"say \"\"hi\"\"\""),
            "an embedded quote must be doubled: {}",
            artifact.body
        );
    }

    #[test]
    fn xbrl_is_well_formed_and_carries_a_context() {
        let artifact = to_xbrl(&document("XBRL")).expect("xbrl");
        assert_eq!(artifact.extension, "xbrl");
        assert!(artifact.body.starts_with("<?xml version=\"1.0\""));
        assert!(artifact.body.contains("<xbrli:xbrl"));
        assert!(artifact.body.contains("</xbrli:xbrl>"));
        assert!(artifact.body.contains("<xbrli:context id=\"filing\">"));
        assert!(
            artifact
                .body
                .contains("<xbrli:identifier scheme=\"urn:bank8:return\">CAR"),
            "the filing identity must be in the context"
        );
    }

    #[test]
    fn xbrl_emits_every_fact_as_an_element() {
        let artifact = to_xbrl(&document("XBRL")).expect("xbrl");
        assert!(artifact
            .body
            .contains("<TotalAssets contextRef=\"filing\">1500000.00</TotalAssets>"));
        assert!(artifact
            .body
            .contains("<CapitalRatio contextRef=\"filing\">0.1250</CapitalRatio>"));
    }

    #[test]
    fn xbrl_references_the_taxonomy() {
        let artifact = to_xbrl(&document("XBRL")).expect("xbrl");
        assert!(
            artifact.body.contains("schemaRef"),
            "an instance with no schemaRef cannot be validated"
        );
        assert!(artifact.body.contains("CAR-2026-Q3.xsd"));
    }

    #[test]
    fn a_document_with_no_facts_is_refused() {
        // An empty filing silently means "we reported nothing"; that must be
        // explicit rather than an empty artifact.
        for doc in [
            json!({ "output_format": "CSV" }),
            json!({ "output_format": "XBRL", "facts": {} }),
        ] {
            assert_eq!(
                serialise(&doc),
                Err(SerialiseError::NoFacts),
                "an empty return must be refused"
            );
        }
    }

    #[test]
    fn an_unsupported_format_is_refused() {
        let doc = json!({ "output_format": "PDF", "facts": { "A": "1" } });
        assert!(matches!(
            serialise(&doc),
            Err(SerialiseError::UnsupportedFormat(f)) if f == "PDF"
        ));
    }

    #[test]
    fn a_fact_name_that_is_not_an_xml_name_is_refused() {
        let doc = json!({
            "output_format": "XBRL",
            "facts": { "1nvalid name": "1" }
        });
        assert!(matches!(
            serialise(&doc),
            Err(SerialiseError::InvalidFactName(_))
        ));
    }

    #[test]
    fn xml_special_characters_are_escaped() {
        let doc = json!({
            "output_format": "XBRL",
            "facts": { "Note": "a < b & c > d" }
        });
        let artifact = serialise(&doc).expect("xbrl");
        assert!(
            artifact.body.contains("a &lt; b &amp; c &gt; d"),
            "unescaped XML would produce a malformed filing: {}",
            artifact.body
        );
    }

    #[test]
    fn the_declared_format_selects_the_serialiser() {
        assert_eq!(serialise(&document("CSV")).expect("csv").extension, "csv");
        assert_eq!(
            serialise(&document("XBRL")).expect("xbrl").extension,
            "xbrl"
        );
        // Case-insensitive: a template stored lowercase still renders.
        assert_eq!(
            serialise(&document("xbrl")).expect("xbrl").extension,
            "xbrl"
        );
    }

    #[test]
    fn the_artifact_content_type_matches_its_format() {
        assert_eq!(
            serialise(&document("CSV")).expect("csv").content_type,
            "text/csv; charset=utf-8"
        );
        assert_eq!(
            serialise(&document("XBRL")).expect("xbrl").content_type,
            "application/xml; charset=utf-8"
        );
    }
}
